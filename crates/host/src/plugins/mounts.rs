//! Selects filesystem operations from installed manifests and session grants.

use super::*;
use crate::services::{Operation, mcp::McpTool};
use ansi_plugin::{Decision, Permission, decide};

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

impl PluginService {
    /// Discovers MCP tools covered by this caller's plugin grants.
    ///
    /// Reuses host credentials and connections. Unlisted tools and tools
    /// requiring human approval are not exposed to model callers.
    /// Discovery runs on the plugin runtime; this synchronous call waits for its result.
    ///
    /// # Errors
    /// Returns an error if an authorized plugin cannot authenticate or discover tools.
    pub fn filesystem_tools(
        self: &Arc<Self>,
        grants: &BTreeMap<String, Grants>,
        source: Source,
    ) -> Result<Vec<MountedTool>, PluginError> {
        let runtime = self.runtime.as_ref().ok_or_else(|| {
            PluginError::new(
                ErrorCode::ConnectorUnavailable,
                "plugin runtime has stopped",
            )
        })?;
        let runtime = Arc::clone(runtime);
        let service = Arc::clone(self);
        let grants = grants.clone();
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        runtime.handle().clone().spawn(async move {
            let result = async {
                let mut mounted = Vec::new();
                for installed in service.inner.installed().map_err(|error| {
                    PluginError::new(ErrorCode::ConnectorUnavailable, error.to_string())
                })? {
                    let plugin_help = installed
                        .help_path()
                        .and_then(|path| std::fs::read_to_string(path).ok())
                        .map(|text| text.trim().to_owned())
                        .filter(|text| !text.is_empty());
                    let manifest = installed.manifest;
                    let Some(grants) = grants.get(manifest.name.as_str()) else {
                        continue;
                    };
                    let mut allowed: BTreeMap<String, Permission> = BTreeMap::new();
                    for (name, &permission) in &manifest.tools {
                        match decide(permission, grants, source) {
                            Decision::Denied | Decision::ApprovalRequired => continue,
                            Decision::Allowed => {
                                allowed.insert(name.clone(), permission);
                            }
                        }
                    }
                    if allowed.is_empty() {
                        continue;
                    }
                    let (Some(mcp_url), Some(auth)) = (&manifest.mcp, &manifest.auth) else {
                        continue;
                    };
                    let credentials =
                        service.inner.config.credentials.as_ref().ok_or_else(|| {
                            PluginError::new(
                                ErrorCode::AuthenticationRequired,
                                "no credential store; HOME is not set",
                            )
                        })?;
                    let key = ProviderKey::of(auth.provider, mcp_url);
                    let account = credentials.resolve_account(&manifest, &key, None)?;
                    let connection = service
                        .inner
                        .connection(credentials, &manifest, &key, &account)
                        .await?;
                    let client = connection.client.protocol_client();
                    let tools = match client.list_tools().await {
                        Ok(tools) => tools,
                        Err(error) => {
                            let error = PluginError::from(crate::mcp::McpError::from(error));
                            service.inner.forget(&manifest, &account, &error).await;
                            return Err(error);
                        }
                    };
                    for tool in tools {
                        let name = tool.name.to_string();
                        let Some(permission) = allowed.remove(&name) else {
                            continue;
                        };
                        let operation = McpTool::shared(
                            tool,
                            Arc::clone(&client),
                            runtime.handle().clone(),
                            runtime.clone(),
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
                    if !allowed.is_empty() {
                        return Err(PluginError::new(
                            ErrorCode::ToolUnavailable,
                            format!(
                                "{}: an authorized manifest tool is absent from the MCP catalogue",
                                manifest.name
                            ),
                        ));
                    }
                }
                Ok(mounted)
            }
            .await;
            let _sent = sender.send(result);
        });
        receiver.recv().map_err(|error| {
            PluginError::new(
                ErrorCode::ConnectorUnavailable,
                format!("tool discovery stopped before returning a result: {error}"),
            )
        })?
    }
}
