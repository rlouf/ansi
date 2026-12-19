//! Selects filesystem operations from installed manifests and session grants.

use super::*;
use crate::services::{
    Operation,
    mcp::{CallGuard, CallPolicy, McpTool, Policy, PolicySource, PolicyTool},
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
    /// Granted plugins that failed authentication, connection, or catalogue validation.
    pub unavailable: Vec<UnavailablePlugin>,
}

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
    /// # Errors
    /// Returns an error only when the plugin runtime has stopped or a plugin
    /// manifest directory cannot be read/parsed.
    pub fn discover_filesystem_tools(
        self: &Arc<Self>,
        grants: &BTreeMap<String, Grants>,
        source: Source,
        workspace: Option<&Path>,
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

        let service = Arc::clone(self);
        let workspace = workspace.map(Path::to_path_buf);
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let handle = runtime.handle().clone();
        runtime.spawn(async move {
            let mut tasks = Vec::with_capacity(candidates.len());
            for (manifest, plugin_dir, plugin_help, allowed, trusted) in candidates {
                let service = Arc::clone(&service);
                let handle = handle.clone();
                let workspace = workspace.clone();
                let server = manifest.name.to_string();
                let description = Some(manifest.description.clone());
                let task = tokio::spawn(async move {
                    let result = discover_one_plugin(
                        &service,
                        &handle,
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
            for task in tasks {
                match task.await {
                    Ok((_, _, Ok(tools))) => discovered.tools.extend(tools),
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

#[allow(clippy::too_many_arguments)]
async fn discover_one_plugin(
    service: &Arc<PluginService>,
    handle: &tokio::runtime::Handle,
    manifest: &PluginManifest,
    plugin_dir: &Path,
    workspace: Option<&Path>,
    trusted: bool,
    plugin_help: Option<String>,
    allowed: BTreeMap<String, Permission>,
) -> Result<Vec<MountedTool>, PluginError> {
    // A policy is a promise to check every call. A runtime with no guard
    // cannot keep it, so the plugin stays unmounted instead of running
    // unguarded, and nothing is connected. An untrusted manifest falls
    // through to the connection plan's refusal.
    let guarded = match manifest.policy.as_deref().filter(|_| trusted) {
        None => None,
        Some(policy) => match &service.inner.config.guard {
            Some(guard) => Some((guard, policy)),
            None => {
                return Err(PluginError::new(
                    ErrorCode::PermissionDenied,
                    format!(
                        "{}: the manifest names the policy `{policy}`, but this runtime has no policy guard to enforce it; its tools are not mounted",
                        manifest.name
                    ),
                ));
            }
        },
    };
    let (connection, connection_key) = service
        .inner
        .connection_for_plugin(manifest, plugin_dir, workspace, trusted)
        .await?;
    let client = connection.client.protocol_client();
    // ConnectionPlan rejects workspace hooks before connecting, including
    // when the transport itself is HTTP or the connection is cached.
    let policy = manifest.hooks.as_ref().map(|hooks| {
        Arc::new(Policy {
            plugin: manifest.name.to_string(),
            directory: plugin_dir.to_owned(),
            hooks: hooks.clone(),
        })
    });

    let (mut tools, mut from_cache) = match connection.list_tools(false).await {
        Ok(result) => result,
        Err(error) => {
            let error = PluginError::from(error);
            service.inner.forget_key(&connection_key, &error).await;
            return Err(error);
        }
    };

    loop {
        // Loaded against the catalogue the tools are mounted from, so a
        // refreshed catalogue is checked again.
        let guard = guarded
            .map(|(guard, policy)| {
                load_policy(guard.as_ref(), manifest, plugin_dir, policy, &tools)
            })
            .transpose()?;
        let mut remaining = allowed.clone();
        let mut mounted = Vec::new();
        for tool in tools {
            let name = tool.name.to_string();
            let Some(permission) = remaining.remove(&name) else {
                continue;
            };
            let operation = McpTool::shared(
                tool,
                Arc::clone(&client),
                handle.clone(),
                policy.clone(),
                guard.clone(),
            );
            mounted.push(MountedTool {
                server: manifest.name.to_string(),
                server_description: Some(manifest.description.clone()),
                server_help: plugin_help.clone(),
                tool: name,
                permission,
                operation: Arc::new(operation),
            });
        }
        if remaining.is_empty() {
            return Ok(mounted);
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

/// Hands the guard the policy the manifest names and the tools the manifest
/// authorizes, as the server lists them. A policy that does not load leaves
/// the plugin unmounted.
fn load_policy(
    guard: &dyn CallGuard,
    manifest: &PluginManifest,
    plugin_dir: &Path,
    policy: &str,
    catalogue: &[crate::mcp::client::Tool],
) -> Result<Arc<dyn CallPolicy>, PluginError> {
    let tools: Vec<PolicyTool<'_>> = catalogue
        .iter()
        .filter(|tool| manifest.tools.contains_key(tool.name.as_ref()))
        .map(|tool| PolicyTool {
            name: tool.name.as_ref(),
            description: tool.description.as_deref(),
            input_schema: tool.input_schema.as_ref(),
        })
        .collect();
    guard
        .load(&PolicySource {
            plugin: manifest.name.as_str(),
            directory: plugin_dir,
            policy,
            tools: &tools,
        })
        .map_err(|error| {
            PluginError::new(
                ErrorCode::PermissionDenied,
                format!(
                    "{}: the policy `{policy}` could not be loaded, so its tools are not mounted: {error}",
                    manifest.name
                ),
            )
        })
}
