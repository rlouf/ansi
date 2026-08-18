//! Statically composes tool providers and model profiles into one CLI runtime.

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crate::coding_tools::{
    CodingToolExecutor, FilesystemCodingTools, ToolErrorCode, ToolExecution, ToolProvider,
};
use crate::conversation::ToolCall;
use crate::model::ModelToolDefinition;
use crate::model_profile::{ModelProfile, ModelProfileConfig, ModelProfileError};

/// Reports an invalid statically composed harness.
#[derive(Debug)]
pub enum HarnessError {
    /// The workspace root could not be opened as a canonical directory.
    Workspace(std::io::Error),
    /// Two providers registered the same provider-visible function name.
    DuplicateTool {
        /// Stores the duplicated function name.
        name: String,
    },
    /// A profile definition could not be resolved against the tool registry.
    Profile {
        /// Stores the profile identity being resolved.
        identity: String,
        /// Stores the underlying profile error.
        source: ModelProfileError,
    },
    /// Two compiled profiles have the same stable identity.
    DuplicateProfile {
        /// Stores the duplicated profile identity.
        identity: String,
    },
    /// No default profile was configured.
    MissingDefaultProfile,
    /// A default, alias target, or CLI selection names no compiled profile.
    UnknownProfile {
        /// Stores the unresolved identity or alias.
        identity: String,
        /// Stores the compiled profile identities for diagnostics.
        available: Vec<String>,
    },
    /// An alias conflicts with a profile identity or another alias.
    DuplicateProfileAlias {
        /// Stores the conflicting alias.
        alias: String,
    },
}

impl fmt::Display for HarnessError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Workspace(error) => write!(formatter, "workspace setup failed: {error}"),
            Self::DuplicateTool { name } => write!(formatter, "duplicate compiled tool {name}"),
            Self::Profile { identity, source } => {
                write!(formatter, "profile {identity} is invalid: {source}")
            }
            Self::DuplicateProfile { identity } => {
                write!(formatter, "duplicate compiled profile {identity}")
            }
            Self::MissingDefaultProfile => formatter.write_str("harness has no default profile"),
            Self::UnknownProfile {
                identity,
                available,
            } => write!(
                formatter,
                "unknown profile {identity}; compiled profiles are {}",
                available.join(", ")
            ),
            Self::DuplicateProfileAlias { alias } => {
                write!(formatter, "duplicate compiled profile alias {alias}")
            }
        }
    }
}

impl Error for HarnessError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Workspace(error) => Some(error),
            Self::Profile { source, .. } => Some(source),
            Self::DuplicateTool { .. }
            | Self::DuplicateProfile { .. }
            | Self::MissingDefaultProfile
            | Self::UnknownProfile { .. }
            | Self::DuplicateProfileAlias { .. } => None,
        }
    }
}

enum PendingProfile {
    Config(ModelProfileConfig),
    Resolved(ModelProfile),
}

/// Builds one statically configured [`Harness`].
pub struct HarnessBuilder {
    root: PathBuf,
    include_builtin_tools: bool,
    providers: Vec<Box<dyn ToolProvider>>,
    profiles: Vec<PendingProfile>,
    aliases: Vec<(String, String)>,
    default_profile: Option<String>,
}

impl HarnessBuilder {
    fn new(root: impl AsRef<Path>) -> Self {
        Self {
            root: root.as_ref().to_path_buf(),
            include_builtin_tools: false,
            providers: Vec::new(),
            profiles: Vec::new(),
            aliases: Vec::new(),
            default_profile: None,
        }
    }

    /// Includes the built-in Pi and Claude-compatible filesystem functions.
    #[must_use]
    pub const fn with_builtin_tools(mut self) -> Self {
        self.include_builtin_tools = true;
        self
    }

    /// Adds a compiled provider of one or more functions.
    #[must_use]
    pub fn tool_provider(mut self, provider: impl ToolProvider + 'static) -> Self {
        self.providers.push(Box::new(provider));
        self
    }

    /// Adds a profile definition to resolve against all compiled providers.
    #[must_use]
    pub fn profile(mut self, profile: ModelProfileConfig) -> Self {
        self.profiles.push(PendingProfile::Config(profile));
        self
    }

    /// Adds an already-resolved profile, primarily for packaged built-ins.
    #[must_use]
    pub fn resolved_profile(mut self, profile: ModelProfile) -> Self {
        self.profiles.push(PendingProfile::Resolved(profile));
        self
    }

    /// Adds a backwards-compatible name for one compiled profile identity.
    #[must_use]
    pub fn profile_alias(mut self, alias: impl Into<String>, profile: impl Into<String>) -> Self {
        self.aliases.push((alias.into(), profile.into()));
        self
    }

    /// Selects the profile used when the CLI omits `--profile`.
    #[must_use]
    pub fn default_profile(mut self, identity: impl Into<String>) -> Self {
        self.default_profile = Some(identity.into());
        self
    }

    /// Validates and resolves all compiled tools, profiles, aliases, and defaults.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid workspace, duplicate registrations,
    /// unresolved profile tools, or an invalid default or alias target.
    pub fn build(mut self) -> Result<Harness, HarnessError> {
        let root = fs::canonicalize(&self.root).map_err(HarnessError::Workspace)?;
        if !fs::metadata(&root)
            .map_err(HarnessError::Workspace)?
            .is_dir()
        {
            return Err(HarnessError::Workspace(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "workspace root is not a directory",
            )));
        }
        if self.include_builtin_tools {
            let tools = FilesystemCodingTools::new(&root).map_err(HarnessError::Workspace)?;
            self.providers.insert(0, Box::new(tools));
        }

        let tools = ToolRouter::new(root, self.providers)?;
        let mut profiles = BTreeMap::new();
        for pending in self.profiles {
            let profile = match pending {
                PendingProfile::Config(config) => {
                    let identity = config.identity().as_str().to_owned();
                    config
                        .resolve(tools.definitions())
                        .map_err(|source| HarnessError::Profile { identity, source })?
                }
                PendingProfile::Resolved(profile) => {
                    for name in profile.tool_names() {
                        if !tools.has_tool(name) {
                            return Err(HarnessError::Profile {
                                identity: profile.identity().as_str().to_owned(),
                                source: ModelProfileError::UnsupportedTool {
                                    name: name.to_owned(),
                                },
                            });
                        }
                    }
                    profile
                }
            };
            let identity = profile.identity().as_str().to_owned();
            if profiles.insert(identity.clone(), profile).is_some() {
                return Err(HarnessError::DuplicateProfile { identity });
            }
        }
        let available = profiles.keys().cloned().collect::<Vec<_>>();
        let Some(default_profile) = self.default_profile else {
            return Err(HarnessError::MissingDefaultProfile);
        };
        if !profiles.contains_key(&default_profile) {
            return Err(HarnessError::UnknownProfile {
                identity: default_profile,
                available,
            });
        }
        let mut aliases = BTreeMap::new();
        for (alias, target) in self.aliases {
            if profiles.contains_key(&alias)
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
            tools,
            profiles,
            aliases,
            default_profile,
        })
    }
}

/// A validated runtime composed from statically compiled tools and profiles.
pub struct Harness {
    tools: ToolRouter,
    profiles: BTreeMap<String, ModelProfile>,
    aliases: BTreeMap<String, String>,
    default_profile: String,
}

impl Harness {
    /// Starts a harness builder for one workspace root.
    #[must_use]
    pub fn builder(root: impl AsRef<Path>) -> HarnessBuilder {
        HarnessBuilder::new(root)
    }

    /// Builds the packaged Pi-default harness used by the repository binary.
    ///
    /// # Errors
    ///
    /// Returns an error when the workspace cannot be opened or a packaged
    /// invariant is invalid.
    pub fn builtin(root: impl AsRef<Path>) -> Result<Self, HarnessError> {
        Self::builder(root)
            .with_builtin_tools()
            .resolved_profile(ModelProfile::pi())
            .resolved_profile(ModelProfile::claude_code())
            .resolved_profile(ModelProfile::shell_command())
            .profile_alias("hybrid-typed-shell", "shell-command")
            .default_profile("pi")
            .build()
    }

    /// Returns the compiled profile identities in stable order.
    pub fn profile_names(&self) -> impl ExactSizeIterator<Item = &str> {
        self.profiles.keys().map(String::as_str)
    }

    /// Returns the profile selected when `--profile` is omitted.
    #[must_use]
    pub fn default_profile(&self) -> &str {
        &self.default_profile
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

    pub(crate) fn into_session(
        self,
        requested: Option<&str>,
    ) -> Result<(ToolRouter, ModelProfile), HarnessError> {
        let requested = requested.unwrap_or(&self.default_profile);
        let identity = self
            .aliases
            .get(requested)
            .map_or(requested, String::as_str);
        let Some(profile) = self.profiles.get(identity).cloned() else {
            return Err(HarnessError::UnknownProfile {
                identity: requested.to_owned(),
                available: self.profiles.keys().cloned().collect(),
            });
        };
        Ok((self.tools, profile))
    }
}

/// Routes calls to the provider that registered each function name.
pub(crate) struct ToolRouter {
    root: PathBuf,
    providers: Vec<Box<dyn ToolProvider>>,
    routes: BTreeMap<String, usize>,
    definitions: Vec<ModelToolDefinition>,
}

impl ToolRouter {
    fn new(root: PathBuf, providers: Vec<Box<dyn ToolProvider>>) -> Result<Self, HarnessError> {
        let mut routes = BTreeMap::new();
        let mut definitions = Vec::new();
        for (provider_index, provider) in providers.iter().enumerate() {
            for definition in provider.definitions() {
                let name = definition.name().to_owned();
                if routes.insert(name.clone(), provider_index).is_some() {
                    return Err(HarnessError::DuplicateTool { name });
                }
                definitions.push(definition);
            }
        }
        Ok(Self {
            root,
            providers,
            routes,
            definitions,
        })
    }

    fn definitions(&self) -> &[ModelToolDefinition] {
        &self.definitions
    }

    fn has_tool(&self, name: &str) -> bool {
        self.routes.contains_key(name)
    }
}

impl CodingToolExecutor for ToolRouter {
    fn root(&self) -> &Path {
        &self.root
    }

    fn execute(&mut self, call: &ToolCall) -> ToolExecution {
        let Some(provider_index) = self.routes.get(call.name()).copied() else {
            return ToolExecution::error(
                ToolErrorCode::UnknownTool,
                format!("no compiled provider owns tool {}", call.name()),
            );
        };
        self.providers[provider_index].execute(call)
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use crate::model_profile::ProfileIdentity;

    struct EchoTools;

    impl ToolProvider for EchoTools {
        fn definitions(&self) -> Vec<ModelToolDefinition> {
            vec![ModelToolDefinition::new(
                "echo",
                "Return one value.",
                serde_json::json!({
                    "type": "object",
                    "properties": {"value": {"type": "string"}},
                    "required": ["value"],
                    "additionalProperties": false
                }),
            )]
        }

        fn execute(&mut self, call: &ToolCall) -> ToolExecution {
            let value = serde_json::from_str::<serde_json::Value>(call.arguments_json())
                .ok()
                .and_then(|arguments| arguments["value"].as_str().map(str::to_owned));
            value.map_or_else(
                || ToolExecution::error(ToolErrorCode::InvalidArguments, "value is required"),
                ToolExecution::success,
            )
        }
    }

    fn echo_profile() -> ModelProfileConfig {
        ModelProfileConfig::new(
            crate::model_profile::ProfileIdentity::new("echo-agent"),
            ["echo"],
            "Use echo when requested.",
        )
        .unwrap()
    }

    #[test]
    fn custom_provider_and_profile_resolve_and_route() {
        let workspace = TempDir::new().unwrap();
        let harness = Harness::builder(workspace.path())
            .tool_provider(EchoTools)
            .profile(echo_profile())
            .default_profile("echo-agent")
            .build()
            .unwrap();

        assert_eq!(harness.profile_names().collect::<Vec<_>>(), ["echo-agent"]);
        let (mut tools, profile) = harness.into_session(None).unwrap();
        assert_eq!(profile.tool_names().collect::<Vec<_>>(), ["echo"]);
        let result = CodingToolExecutor::execute(
            &mut tools,
            &ToolCall::new("call_1", "echo", r#"{"value":"hello"}"#),
        );
        assert_eq!(result.content(), "hello");
        assert!(!result.is_error());
    }

    #[test]
    fn harness_validation_rejects_unknown_profile_tools_and_duplicate_providers() {
        let workspace = TempDir::new().unwrap();
        let missing = ModelProfileConfig::new(
            ProfileIdentity::new("missing"),
            ["not_compiled"],
            "Try a missing function.",
        )
        .unwrap();
        assert!(matches!(
            Harness::builder(workspace.path())
                .tool_provider(EchoTools)
                .profile(missing)
                .default_profile("missing")
                .build(),
            Err(HarnessError::Profile {
                source: ModelProfileError::UnsupportedTool { .. },
                ..
            })
        ));

        assert!(matches!(
            Harness::builder(workspace.path())
                .tool_provider(EchoTools)
                .tool_provider(EchoTools)
                .profile(echo_profile())
                .default_profile("echo-agent")
                .build(),
            Err(HarnessError::DuplicateTool { name }) if name == "echo"
        ));
    }
}
