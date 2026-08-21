//! Statically composes capability providers and authored model profiles.

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use crate::capability::{
    Capability, CapabilityDefinition, CapabilityErrorCode, CapabilityExecutor, CapabilityId,
    CapabilityInvocation, CapabilityOutcome, CapabilityProvider, CapabilitySetupError,
    SessionContext,
};
use crate::provider::conversation::ConversationError;
use crate::provider::model::ConversationModel;
use crate::runtime::agent::AgentEnvironment;
use crate::runtime::agent::CodingAgent;
use crate::semantic::action::Action;
use crate::semantic::observation::{
    ActionRejected, Observation, RejectionReason, WorkspaceObserved,
};
use crate::semantic::refs::WorkspaceRevision;
use crate::surface::presentation::{ModelSurface, SurfaceError};
use crate::surface::profile::ModelProfile;
use crate::world::filesystem::FilesystemProvider;
use crate::world::{World, WorldError};

/// Reports an invalid composition, selection, or session setup.
#[derive(Debug)]
pub enum HarnessError {
    /// A provider registered an empty internal identity.
    EmptyCapabilityId,
    /// Two providers registered the same internal capability.
    DuplicateCapability {
        /// Stores the duplicated internal identity.
        tool: CapabilityId,
    },
    /// A canonical definition did not contain an object-shaped parameter schema.
    InvalidDefinition {
        /// Stores the invalid internal identity.
        tool: CapabilityId,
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
    /// A default, alias target, or caller selection names no compiled profile.
    UnknownProfile {
        /// Stores the unresolved selector.
        identity: String,
        /// Stores the selectable profile identities.
        available: Vec<String>,
    },
    /// An alias conflicts with a profile identity or another alias.
    DuplicateProfileAlias {
        /// Stores the conflicting alias.
        alias: String,
    },
    /// The workspace or one provider could not initialize for a session.
    SessionSetup(CapabilitySetupError),
    /// More than one provider attempted to own ambient world state.
    MultipleWorlds,
}

impl fmt::Display for HarnessError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyCapabilityId => {
                formatter.write_str("internal capability IDs cannot be empty")
            }
            Self::DuplicateCapability { tool } => {
                write!(formatter, "duplicate internal capability {}", tool.as_str())
            }
            Self::InvalidDefinition { tool } => write!(
                formatter,
                "internal capability {} has a non-object parameter schema",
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
                "--profile is required; compiled profiles are {}",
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
            Self::DuplicateProfileAlias { alias } => {
                write!(formatter, "duplicate profile alias {alias}")
            }
            Self::SessionSetup(error) => write!(formatter, "tool session setup failed: {error}"),
            Self::MultipleWorlds => {
                formatter.write_str("only one provider may own the session world")
            }
        }
    }
}

impl Error for HarnessError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Profile { source, .. } => Some(source),
            Self::SessionSetup(source) => Some(source),
            _ => None,
        }
    }
}

struct SingleCapabilityProvider {
    capability: Arc<dyn Capability>,
    definition: CapabilityDefinition,
}

impl CapabilityProvider for SingleCapabilityProvider {
    fn definitions(&self) -> Vec<CapabilityDefinition> {
        vec![self.definition.clone()]
    }

    fn start(
        &self,
        context: &SessionContext,
    ) -> Result<Option<Box<dyn CapabilityExecutor>>, CapabilitySetupError> {
        Ok(Some(Box::new(SingleCapabilityExecutor {
            capability_id: self.definition.id().clone(),
            capability: Arc::clone(&self.capability),
            context: context.clone(),
        })))
    }
}

struct SingleCapabilityExecutor {
    capability_id: CapabilityId,
    capability: Arc<dyn Capability>,
    context: SessionContext,
}

impl CapabilityExecutor for SingleCapabilityExecutor {
    fn execute(&mut self, invocation: CapabilityInvocation) -> CapabilityOutcome {
        if invocation.capability_id() != &self.capability_id {
            return CapabilityOutcome::error(
                CapabilityErrorCode::UnknownCapability,
                format!(
                    "capability executor does not own {}",
                    invocation.capability_id().as_str()
                ),
            );
        }
        let (_capability_id, arguments) = invocation.into_parts();
        self.capability.execute(&self.context, arguments)
    }
}

/// Builds one reusable, workspace-independent [`Harness`].
pub struct HarnessBuilder {
    providers: Vec<Box<dyn CapabilityProvider>>,
    profiles: Vec<ModelProfile>,
    aliases: Vec<(String, String)>,
    default_profile: Option<String>,
}

impl HarnessBuilder {
    fn new() -> Self {
        Self {
            providers: Vec::new(),
            profiles: Vec::new(),
            aliases: Vec::new(),
            default_profile: None,
        }
    }

    /// Adds a provider of one or more canonical capabilities.
    #[must_use]
    pub fn provider(mut self, provider: impl CapabilityProvider + 'static) -> Self {
        self.providers.push(Box::new(provider));
        self
    }

    /// Adds one independently executable capability.
    #[must_use]
    pub fn capability(mut self, capability: impl Capability + 'static) -> Self {
        let definition = capability.definition();
        self.providers.push(Box::new(SingleCapabilityProvider {
            capability: Arc::new(capability),
            definition,
        }));
        self
    }

    /// Registers one authored profile.
    #[must_use]
    pub fn profile(mut self, profile: ModelProfile) -> Self {
        self.profiles.push(profile);
        self
    }

    /// Registers a profile and selects it when the CLI omits `--profile`.
    #[must_use]
    pub fn default_profile(mut self, profile: ModelProfile) -> Self {
        self.default_profile = Some(profile.identity().as_str().to_owned());
        self.profiles.push(profile);
        self
    }

    /// Adds a backwards-compatible selector for one profile identity.
    #[must_use]
    pub fn profile_alias(mut self, alias: impl Into<String>, profile: impl Into<String>) -> Self {
        self.aliases.push((alias.into(), profile.into()));
        self
    }

    /// Validates all internal definitions, profiles, aliases, and default semantics.
    pub fn build(self) -> Result<Harness, HarnessError> {
        let mut registered_tools = BTreeSet::new();
        let mut provider_tools = Vec::with_capacity(self.providers.len());
        for provider in &self.providers {
            let mut owned = Vec::new();
            for definition in provider.definitions() {
                if definition.id().as_str().trim().is_empty() {
                    return Err(HarnessError::EmptyCapabilityId);
                }
                if !definition.canonical_parameters().is_object() {
                    return Err(HarnessError::InvalidDefinition {
                        tool: definition.id().clone(),
                    });
                }
                if !registered_tools.insert(definition.id().clone()) {
                    return Err(HarnessError::DuplicateCapability {
                        tool: definition.id().clone(),
                    });
                }
                owned.push(definition.id().clone());
            }
            provider_tools.push(owned);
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

        let mut aliases = BTreeMap::new();
        for (alias, target) in self.aliases {
            if alias.trim().is_empty()
                || profiles.contains_key(&alias)
                || aliases.insert(alias.clone(), target.clone()).is_some()
            {
                return Err(HarnessError::DuplicateProfileAlias { alias });
            }
            if !profiles.contains_key(&target) {
                return Err(HarnessError::UnknownProfile {
                    identity: target,
                    available: profiles.keys().cloned().collect(),
                });
            }
        }

        Ok(Harness {
            providers: self.providers,
            provider_tools,
            profiles,
            aliases,
            default_profile,
        })
    }
}

struct CompiledProfile {
    profile: ModelProfile,
    surface: ModelSurface,
}

/// A validated, reusable runtime composed from static providers and profiles.
pub struct Harness {
    providers: Vec<Box<dyn CapabilityProvider>>,
    provider_tools: Vec<Vec<CapabilityId>>,
    profiles: BTreeMap<String, CompiledProfile>,
    aliases: BTreeMap<String, String>,
    default_profile: Option<String>,
}

impl Harness {
    /// Starts a workspace-independent harness builder.
    #[must_use]
    pub fn builder() -> HarnessBuilder {
        HarnessBuilder::new()
    }

    /// Builds the packaged Pi-default runtime used by the repository binary.
    pub fn builtin() -> Result<Self, HarnessError> {
        Self::builder()
            .provider(FilesystemProvider)
            .default_profile(ModelProfile::pi())
            .profile(ModelProfile::claude_code())
            .profile(ModelProfile::shell_command())
            .profile_alias("hybrid-typed-shell", "shell-command")
            .build()
    }

    /// Returns the compiled profile identities in stable order.
    pub fn profile_names(&self) -> impl ExactSizeIterator<Item = &str> {
        self.profiles.keys().map(String::as_str)
    }

    /// Returns the profile selected when `--profile` is omitted, if configured.
    #[must_use]
    pub fn default_profile(&self) -> Option<&str> {
        self.default_profile.as_deref()
    }

    pub(crate) fn profile_selectors(&self) -> impl Iterator<Item = &str> {
        self.profiles
            .keys()
            .map(String::as_str)
            .chain(self.aliases.keys().map(String::as_str))
    }

    /// Runs the standard CLI using this compiled harness.
    #[must_use]
    pub fn run_cli(self) -> ExitCode {
        crate::run_coding_cli_with(self)
    }

    /// Creates a workspace-bound session using a profile identity or harness default.
    pub fn session(
        &self,
        root: impl AsRef<Path>,
        requested: Option<&str>,
    ) -> Result<HarnessSession, HarnessError> {
        let (tools, world, profile, surface) = self.start_session(root, requested)?;
        Ok(HarnessSession {
            tools: SessionEnvironment {
                router: tools,
                world,
            },
            profile,
            surface,
        })
    }

    pub(crate) fn start_session(
        &self,
        root: impl AsRef<Path>,
        requested: Option<&str>,
    ) -> Result<(CapabilityRouter, Box<dyn World>, ModelProfile, ModelSurface), HarnessError> {
        let identity = self.resolve_profile(requested)?;
        let compiled = self.profiles.get(identity).expect("resolved profile");
        let context = SessionContext::new(root).map_err(HarnessError::SessionSetup)?;
        let mut executors = Vec::with_capacity(self.providers.len());
        let mut world = None;
        for provider in &self.providers {
            if let Some(candidate) = provider
                .start_world(&context)
                .map_err(HarnessError::SessionSetup)?
                && world.replace(candidate).is_some()
            {
                return Err(HarnessError::MultipleWorlds);
            }
            executors.push(
                provider
                    .start(&context)
                    .map_err(HarnessError::SessionSetup)?,
            );
        }
        let mut routes = BTreeMap::new();
        for (provider_index, tools) in self.provider_tools.iter().enumerate() {
            for tool in tools {
                routes.insert(tool.clone(), provider_index);
            }
        }
        Ok((
            CapabilityRouter {
                root: context.workspace_root().to_path_buf(),
                executors,
                routes,
            },
            world.unwrap_or_else(|| Box::new(EmptyWorld)),
            compiled.profile.clone(),
            compiled.surface.clone(),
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
        let identity = self
            .aliases
            .get(requested)
            .map_or(requested, String::as_str);
        if !self.profiles.contains_key(identity) {
            return Err(HarnessError::UnknownProfile {
                identity: requested.to_owned(),
                available: self.profiles.keys().cloned().collect(),
            });
        }
        Ok(identity)
    }
}

/// A validated workspace-bound session ready to attach to a conversation model.
pub struct HarnessSession {
    tools: SessionEnvironment,
    profile: ModelProfile,
    surface: ModelSurface,
}

impl HarnessSession {
    /// Creates a coding agent using this session's executor, profile, and workspace.
    pub fn into_agent<M>(
        self,
        model: M,
        task: impl Into<String>,
    ) -> Result<CodingAgent<M, SessionEnvironment>, ConversationError>
    where
        M: ConversationModel,
    {
        let root = self.tools.router.root().to_path_buf();
        CodingAgent::from_session(model, self.tools, task, self.profile, self.surface, &root)
    }

    /// Creates an agent that is waiting for its first interactive user turn.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use ansi::Harness;
    /// # use ansi::provider::model::OpenAiChatCompletionsModel;
    /// # fn example(model: OpenAiChatCompletionsModel) -> Result<(), Box<dyn std::error::Error>> {
    /// let harness = Harness::builtin()?;
    /// let session = harness.session(".", None)?;
    /// let agent = session.into_interactive_agent(model);
    /// assert!(agent.conversation().messages().is_empty());
    /// # Ok(())
    /// # }
    /// ```
    pub fn into_interactive_agent<M>(self, model: M) -> CodingAgent<M, SessionEnvironment>
    where
        M: ConversationModel,
    {
        let root = self.tools.router.root().to_path_buf();
        CodingAgent::from_interactive_session(model, self.tools, self.profile, self.surface, &root)
    }

    /// Returns the selected authored profile.
    #[must_use]
    pub const fn profile(&self) -> &ModelProfile {
        &self.profile
    }

    /// Returns the canonical workspace root.
    #[must_use]
    pub fn workspace_root(&self) -> &Path {
        self.tools.router.root()
    }
}

/// Workspace-bound capability executor used by agents created from a harness session.
pub struct SessionEnvironment {
    router: CapabilityRouter,
    world: Box<dyn World>,
}

impl CapabilityExecutor for SessionEnvironment {
    fn execute(&mut self, invocation: CapabilityInvocation) -> CapabilityOutcome {
        self.router.execute(invocation)
    }
}

impl AgentEnvironment for SessionEnvironment {
    fn invalidate_world(&mut self) {
        self.world.invalidate();
    }

    fn observe_world(&mut self) -> Result<WorkspaceObserved, WorldError> {
        self.world.observe()
    }

    fn execute_action(&mut self, action: Action) -> Result<Observation, WorldError> {
        self.world.execute(action)
    }

    fn execute_capability(&mut self, invocation: CapabilityInvocation) -> CapabilityOutcome {
        self.router.execute(invocation)
    }
}

/// Routes canonical invocations to workspace-bound provider executors.
pub(crate) struct CapabilityRouter {
    root: PathBuf,
    executors: Vec<Option<Box<dyn CapabilityExecutor>>>,
    routes: BTreeMap<CapabilityId, usize>,
}

impl CapabilityRouter {
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }
}

impl CapabilityExecutor for CapabilityRouter {
    fn execute(&mut self, invocation: CapabilityInvocation) -> CapabilityOutcome {
        let Some(provider_index) = self.routes.get(invocation.capability_id()).copied() else {
            return CapabilityOutcome::error(
                CapabilityErrorCode::UnknownCapability,
                format!(
                    "no provider owns internal capability {}",
                    invocation.capability_id().as_str()
                ),
            );
        };
        let Some(executor) = self.executors[provider_index].as_mut() else {
            return CapabilityOutcome::error(
                CapabilityErrorCode::UnknownCapability,
                "capability is implemented by the semantic world, not the capability router",
            );
        };
        executor.execute(invocation)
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

    fn execute(&mut self, action: Action) -> Result<Observation, WorldError> {
        Ok(Observation::ActionRejected(ActionRejected {
            action,
            reason: RejectionReason::Unsupported,
            message: "this ansi runtime has no semantic world".to_owned(),
            current_revision: None,
            workspace_revision: WorkspaceRevision::new("empty"),
        }))
    }
}
