//! Selects filesystem operations from installed manifests and session grants.

use super::*;
use crate::host::services::{Operation, Outcome, mcp::McpTool};
use ansi_plugin::{Decision, ToolCatalogue, ToolPolicy, ToolSpec, decide};

/// Names one authorized operation in a session's tool namespace.
pub struct MountedTool {
    /// Names the installed plugin serving the operation.
    pub server: String,
    /// Names the remote MCP tool.
    pub tool: String,
    /// Executes through the shared authenticated connection.
    pub operation: Arc<dyn Operation>,
}

impl PluginService {
    /// Discovers MCP tools covered by this caller's plugin grants.
    ///
    /// Reuses host credentials and connections. Unknown tools, HTTP-only policies,
    /// and policies requiring human approval are not exposed to model callers.
    /// Call from synchronous host code, outside a Tokio task.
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
        runtime.block_on(async {
            let mut mounted = Vec::new();
            for installed in self.inner.installed().map_err(|error| {
                PluginError::new(ErrorCode::ConnectorUnavailable, error.to_string())
            })? {
                let manifest = installed.manifest;
                let Some(grants) = grants.get(manifest.name.as_str()) else {
                    continue;
                };
                let mut allowed: BTreeMap<String, Vec<ToolPolicy>> = BTreeMap::new();
                for (name, policies) in &manifest.tools {
                    for policy in policies {
                        match decide(policy.permission, grants, source) {
                            Decision::Denied | Decision::ApprovalRequired => continue,
                            Decision::Allowed => {}
                        }
                        allowed
                            .entry(name.clone())
                            .or_default()
                            .push(policy.clone());
                    }
                }
                if allowed.is_empty() {
                    continue;
                }
                let credentials = self.inner.config.credentials.as_ref().ok_or_else(|| {
                    PluginError::new(
                        ErrorCode::AuthenticationRequired,
                        "no credential store; HOME is not set",
                    )
                })?;
                let key = ProviderKey::of(manifest.auth.provider, &manifest.server.url);
                let account = credentials.resolve_account(&manifest, &key, None)?;
                let connection = self
                    .inner
                    .connection(credentials, &manifest, &key, &account)
                    .await?;
                let client = connection.client.native();
                let tools = match client.list_tools().await {
                    Ok(tools) => tools,
                    Err(error) => {
                        let error = PluginError::from(crate::host::mcp::McpError::from(error));
                        self.inner.forget(&manifest, &account, &error).await;
                        return Err(error);
                    }
                };
                for tool in tools {
                    let name = tool.name.to_string();
                    let Some(policies) = allowed.remove(&name) else {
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
                        tool: name,
                        operation: Arc::new(AuthorizedOperation {
                            operation,
                            policies,
                        }),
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
        })
    }
}

struct AuthorizedOperation {
    operation: McpTool,
    policies: Vec<ToolPolicy>,
}

impl Operation for AuthorizedOperation {
    fn help(&self) -> String {
        format!(
            "{}\nThe input schema includes the plugin's tool policy restrictions. Fixed fields must be supplied exactly; call does not insert defaults.\n",
            self.operation.help()
        )
    }

    fn schema(&self) -> Value {
        let mut branches = Vec::new();
        for policy in &self.policies {
            branches.push(policy.input_schema.clone());
        }
        json!({"allOf":[self.operation.schema(), {"anyOf":branches}]})
    }

    fn validate(&self, input: &Value) -> io::Result<()> {
        let mut catalogue = ToolCatalogue::default();
        catalogue.insert(
            "input",
            ToolSpec {
                description: String::new(),
                input_schema: self.schema(),
            },
        );
        catalogue
            .validate("input", input)
            .map_err(|error| io::Error::new(io::ErrorKind::PermissionDenied, error.to_string()))
    }

    fn execute(&self, input: Value, cancellation: Arc<AtomicBool>) -> io::Result<Outcome> {
        self.validate(&input)?;
        self.operation.execute(input, cancellation)
    }
}
