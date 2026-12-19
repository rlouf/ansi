//! Selects filesystem operations from installed manifests and session grants.

use super::*;
use crate::mcp::client::{McpClient, Tool};
use crate::project_revision::{POLICY_FILE, PolicySources};
use crate::services::{
    Operation,
    mcp::{
        CallGuard, CallPolicy, Governed, McpTool, Policy, PolicyLayer, PolicySource, PolicyTool,
    },
};
use ansi_plugin::{Decision, ErrorCode, Permission, PluginError, PluginManifest, decide};

/// Names one authorized operation in a session's tool namespace.
pub struct MountedTool {
    /// Names the installed plugin serving the operation.
    pub server: String,
    /// One-line description of the plugin/group shown in `/tools/help` and `/tools/<server>/help`.
    pub server_description: Option<String>,
    /// Optional extra plugin-authored help text appended to `/tools/<server>/help`.
    pub server_help: Option<String>,
    /// Names the remote MCP tool.
    pub tool: String,
    /// Host-declared permission class from the plugin manifest.
    pub permission: Permission,
    /// Executes through the shared authenticated connection.
    pub operation: Arc<dyn Operation>,
}

/// Reports a granted plugin that could not be mounted for a session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnavailablePlugin {
    /// Names the plugin whose tools could not be mounted.
    pub server: String,
    /// One-line plugin description from its manifest, when present.
    pub description: Option<String>,
    /// Why the plugin could not be mounted (for example missing credentials or network error).
    pub error: PluginError,
}

/// Outcome of discovering granted MCP tools across installed and workspace plugins.
#[derive(Default)]
pub struct DiscoveredPlugins {
    /// Tools successfully discovered and authorized for mounting.
    pub tools: Vec<MountedTool>,
    /// Granted plugins that failed authentication, connection, or catalogue
    /// validation, or that the caller's policies could not be enforced for.
    pub unavailable: Vec<UnavailablePlugin>,
}

impl DiscoveredPlugins {
    /// Mounts nothing and says why for each of `servers`: the outcome for a
    /// caller whose policies cannot be read or enforced.
    #[must_use]
    pub fn withheld(servers: impl IntoIterator<Item = String>, reason: &str) -> Self {
        let mut unavailable: Vec<UnavailablePlugin> = servers
            .into_iter()
            .map(|server| UnavailablePlugin {
                server,
                description: None,
                error: PluginError::new(ErrorCode::PermissionDenied, reason),
            })
            .collect();
        unavailable.sort_by(|a, b| a.server.cmp(&b.server));
        Self {
            tools: Vec::new(),
            unavailable,
        }
    }
}

/// One authorized tool a plugin's server lists, before the caller's
/// policies are loaded against the whole catalogue.
struct Found {
    server: Arc<str>,
    description: String,
    help: Option<String>,
    tool: Tool,
    permission: Permission,
    client: Arc<McpClient>,
    hooks: Option<Arc<Policy>>,
}

const NO_GUARD: &str = "policies in `agents/` govern this session, but this runtime has no policy guard to enforce them; no plugin tools are mounted";

impl PluginService {
    /// Discovers MCP tools covered by this caller's plugin grants, failing if
    /// any granted plugin cannot authenticate or discover its tools.
    ///
    /// Reuses host credentials, shared connections, and cached tool catalogues.
    /// Unlisted tools and tools requiring human approval are not exposed to
    /// model callers. Discovery runs concurrently across plugins on the plugin
    /// runtime; this synchronous call waits for its result.
    ///
    /// # Errors
    /// Returns an error if the plugin store cannot be read or any authorized
    /// plugin cannot authenticate or discover tools.
    pub fn filesystem_tools(
        self: &Arc<Self>,
        grants: &BTreeMap<String, Grants>,
        source: Source,
    ) -> Result<Vec<MountedTool>, PluginError> {
        let discovered = self.discover_filesystem_tools(grants, source, None)?;
        if let Some(first) = discovered.unavailable.into_iter().next() {
            return Err(first.error);
        }
        Ok(discovered.tools)
    }

    /// Discovers MCP tools across `<workspace>/plugins` (when supplied) and the
    /// per-user plugin directory, isolating per-plugin failures so one offline
    /// or disconnected plugin does not block other plugins or turns.
    ///
    /// The tools are mounted for a caller that no policy governs. A session
    /// of a project uses [`Self::discover_governed_tools`].
    ///
    /// # Errors
    /// Returns an error only when the plugin runtime has stopped or a plugin
    /// manifest directory cannot be read/parsed.
    pub fn discover_filesystem_tools(
        self: &Arc<Self>,
        grants: &BTreeMap<String, Grants>,
        source: Source,
        workspace: Option<&Path>,
    ) -> Result<DiscoveredPlugins, PluginError> {
        self.discover_governed_tools(grants, source, workspace, &[])
    }

    /// Discovers MCP tools as [`Self::discover_filesystem_tools`] does, for
    /// a caller whose calls must pass `policies`, outermost first.
    ///
    /// The runtime's guard loads the policies once, against every tool the
    /// caller is about to be given, and then decides each call. A caller
    /// that policies govern gets no plugin tools when the runtime has no
    /// guard or the guard cannot load them: each granted plugin is reported
    /// unavailable with the reason, and nothing runs unguarded.
    ///
    /// # Errors
    /// Returns an error only when the plugin runtime has stopped or a plugin
    /// manifest directory cannot be read/parsed.
    pub fn discover_governed_tools(
        self: &Arc<Self>,
        grants: &BTreeMap<String, Grants>,
        source: Source,
        workspace: Option<&Path>,
        policies: &[PolicySources],
    ) -> Result<DiscoveredPlugins, PluginError> {
        let runtime = crate::io_runtime::io_runtime().map_err(|error| {
            PluginError::new(
                ErrorCode::ConnectorUnavailable,
                format!("plugin I/O runtime unavailable: {error}"),
            )
        })?;
        let inventory = self
            .inner
            .inventory_for_workspace(workspace)
            .map_err(|error| {
                PluginError::new(ErrorCode::ConnectorUnavailable, error.to_string())
            })?;

        let mut pre_unavailable = Vec::new();
        for bad in inventory.invalid {
            if grants.contains_key(&bad.name) {
                pre_unavailable.push(UnavailablePlugin {
                    server: bad.name,
                    description: None,
                    error: PluginError::new(
                        ErrorCode::ConnectorUnavailable,
                        format!("invalid manifest: {}", bad.error),
                    ),
                });
            }
        }

        let mut candidates = Vec::new();
        for plugin in inventory.plugins {
            let Some(plugin_grants) = grants.get(plugin.manifest.name.as_str()) else {
                continue;
            };
            let mut allowed: BTreeMap<String, Permission> = BTreeMap::new();
            for (name, &permission) in &plugin.manifest.tools {
                match decide(permission, plugin_grants, source) {
                    Decision::Denied | Decision::ApprovalRequired => continue,
                    Decision::Allowed => {
                        allowed.insert(name.clone(), permission);
                    }
                }
            }
            if allowed.is_empty() || plugin.manifest.mcp.is_none() || plugin.manifest.auth.is_none()
            {
                continue;
            }
            let plugin_help = plugin
                .help_path()
                .and_then(|path| std::fs::read_to_string(path).ok())
                .map(|text| text.trim().to_owned())
                .filter(|text| !text.is_empty());
            let trusted = self.inner.is_trusted_plugin(&plugin.directory);
            candidates.push((
                plugin.manifest,
                plugin.directory,
                plugin_help,
                allowed,
                trusted,
            ));
        }
        if candidates.is_empty() {
            return Ok(DiscoveredPlugins {
                tools: Vec::new(),
                unavailable: pre_unavailable,
            });
        }
        // Policies are a promise to check every call. A runtime with no
        // guard cannot keep it, so nothing is connected or mounted.
        let guard = match (&self.inner.config.guard, policies.is_empty()) {
            (_, true) => None,
            (Some(guard), false) => Some(Arc::clone(guard)),
            (None, false) => {
                let mut withheld = DiscoveredPlugins::withheld(
                    candidates
                        .iter()
                        .map(|(manifest, ..)| manifest.name.to_string()),
                    NO_GUARD,
                );
                withheld.unavailable.extend(pre_unavailable);
                withheld.unavailable.sort_by(|a, b| a.server.cmp(&b.server));
                return Ok(withheld);
            }
        };
        let policies = policies.to_vec();

        let service = Arc::clone(self);
        let workspace = workspace.map(Path::to_path_buf);
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let handle = runtime.handle().clone();
        runtime.spawn(async move {
            let mut tasks = Vec::with_capacity(candidates.len());
            for (manifest, plugin_dir, plugin_help, allowed, trusted) in candidates {
                let service = Arc::clone(&service);
                let workspace = workspace.clone();
                let server = manifest.name.to_string();
                let description = Some(manifest.description.clone());
                let task = tokio::spawn(async move {
                    let result = discover_one_plugin(
                        &service,
                        &manifest,
                        &plugin_dir,
                        workspace.as_deref(),
                        trusted,
                        plugin_help,
                        allowed,
                    )
                    .await;
                    (server, description, result)
                });
                tasks.push(task);
            }

            let mut discovered = DiscoveredPlugins {
                tools: Vec::new(),
                unavailable: pre_unavailable,
            };
            let mut found = Vec::new();
            for task in tasks {
                match task.await {
                    Ok((_, _, Ok(tools))) => found.extend(tools),
                    Ok((server, description, Err(error))) => {
                        discovered.unavailable.push(UnavailablePlugin {
                            server,
                            description,
                            error,
                        });
                    }
                    Err(join_error) => {
                        discovered.unavailable.push(UnavailablePlugin {
                            server: "plugin".to_owned(),
                            description: None,
                            error: PluginError::new(
                                ErrorCode::ConnectorUnavailable,
                                format!("tool discovery task failed: {join_error}"),
                            ),
                        });
                    }
                }
            }
            // The policies are loaded once, against every tool the caller
            // gets, so one policy can speak of several plugins.
            let governed = match &guard {
                Some(guard) if !found.is_empty() => {
                    load_policies(guard.as_ref(), &policies, &found).map(Some)
                }
                _ => Ok(None),
            };
            match governed {
                Ok(policy) => {
                    for tool in found {
                        discovered.tools.push(tool.mount(&handle, policy.as_ref()));
                    }
                }
                Err(error) => {
                    let mut servers = BTreeMap::new();
                    for tool in found {
                        servers.insert(tool.server, tool.description);
                    }
                    for (server, description) in servers {
                        discovered.unavailable.push(UnavailablePlugin {
                            server: server.to_string(),
                            description: Some(description),
                            error: error.clone(),
                        });
                    }
                }
            }
            discovered
                .unavailable
                .sort_by(|a, b| a.server.cmp(&b.server));
            let _sent = sender.send(discovered);
        });
        receiver.recv().map_err(|error| {
            PluginError::new(
                ErrorCode::ConnectorUnavailable,
                format!("tool discovery stopped before returning a result: {error}"),
            )
        })
    }
}

impl Found {
    /// Makes the tool an operation of the caller's namespace, checked by
    /// the caller's policies when it has any.
    fn mount(
        self,
        handle: &tokio::runtime::Handle,
        policy: Option<&Arc<dyn CallPolicy>>,
    ) -> MountedTool {
        let name = self.tool.name.to_string();
        let governed = policy.map(|policy| Governed {
            plugin: Arc::clone(&self.server),
            policy: Arc::clone(policy),
        });
        let operation =
            McpTool::shared(self.tool, self.client, handle.clone(), self.hooks, governed);
        MountedTool {
            server: self.server.to_string(),
            server_description: Some(self.description),
            server_help: self.help,
            tool: name,
            permission: self.permission,
            operation: Arc::new(operation),
        }
    }
}

async fn discover_one_plugin(
    service: &Arc<PluginService>,
    manifest: &PluginManifest,
    plugin_dir: &Path,
    workspace: Option<&Path>,
    trusted: bool,
    plugin_help: Option<String>,
    allowed: BTreeMap<String, Permission>,
) -> Result<Vec<Found>, PluginError> {
    let (connection, connection_key) = service
        .inner
        .connection_for_plugin(manifest, plugin_dir, workspace, trusted)
        .await?;
    let client = connection.client.protocol_client();
    // ConnectionPlan rejects workspace hooks before connecting, including
    // when the transport itself is HTTP or the connection is cached.
    let hooks = manifest.hooks.as_ref().map(|hooks| {
        Arc::new(Policy {
            plugin: manifest.name.to_string(),
            directory: plugin_dir.to_owned(),
            hooks: hooks.clone(),
        })
    });
    let server: Arc<str> = Arc::from(manifest.name.as_str());

    let (mut tools, mut from_cache) = match connection.list_tools(false).await {
        Ok(result) => result,
        Err(error) => {
            let error = PluginError::from(error);
            service.inner.forget_key(&connection_key, &error).await;
            return Err(error);
        }
    };

    loop {
        let mut remaining = allowed.clone();
        let mut found = Vec::new();
        for tool in tools {
            let Some(permission) = remaining.remove(tool.name.as_ref()) else {
                continue;
            };
            found.push(Found {
                server: Arc::clone(&server),
                description: manifest.description.clone(),
                help: plugin_help.clone(),
                tool,
                permission,
                client: Arc::clone(&client),
                hooks: hooks.clone(),
            });
        }
        if remaining.is_empty() {
            return Ok(found);
        }
        if from_cache {
            // Re-fetch once before failing in case the remote catalogue gained tools.
            from_cache = false;
            tools = match connection.list_tools(true).await {
                Ok((fresh, _)) => fresh,
                Err(error) => {
                    let error = PluginError::from(error);
                    service.inner.forget_key(&connection_key, &error).await;
                    return Err(error);
                }
            };
            continue;
        }
        let missing: Vec<&str> = remaining.keys().map(String::as_str).collect();
        return Err(PluginError::new(
            ErrorCode::ToolUnavailable,
            format!(
                "{}: authorized manifest tool(s) absent from the MCP catalogue: {}",
                manifest.name,
                missing.join(", ")
            ),
        ));
    }
}

/// Hands the guard the caller's policies and every tool the caller is
/// about to be given, as the servers list them. Policies that do not load
/// leave the caller without plugin tools.
fn load_policies(
    guard: &dyn CallGuard,
    policies: &[PolicySources],
    found: &[Found],
) -> Result<Arc<dyn CallPolicy>, PluginError> {
    let layers: Vec<PolicyLayer<'_>> = policies
        .iter()
        .map(|policy| PolicyLayer {
            name: &policy.name,
            entry: POLICY_FILE,
            files: &policy.files,
        })
        .collect();
    let tools: Vec<PolicyTool<'_>> = found
        .iter()
        .map(|found| PolicyTool {
            plugin: &found.server,
            name: found.tool.name.as_ref(),
            description: found.tool.description.as_deref(),
            input_schema: found.tool.input_schema.as_ref(),
        })
        .collect();
    guard
        .load(&PolicySource {
            layers: &layers,
            tools: &tools,
        })
        .map_err(|error| {
            PluginError::new(
                ErrorCode::PermissionDenied,
                format!(
                    "the policies in `agents/` that govern this session could not be loaded, so no plugin tools are mounted: {error}"
                ),
            )
        })
}
