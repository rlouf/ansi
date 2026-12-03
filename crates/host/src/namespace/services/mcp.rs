//! Adapts discovered MCP tools to the shared journaled operation interface.
//!
//! The host selects authorized tools and supplies an authenticated connection.
//! Mounting uses the same [`super::JournaledService`] as native web search:
//!
//! ```no_run
//! use ansi_host::services::{JournaledService, mcp::McpTool};
//! use std::sync::Arc;
//!
//! let runtime = Arc::new(tokio::runtime::Runtime::new()?);
//! let client = Arc::new(runtime.block_on(ansi_host::mcp::client::McpClient::connect(
//!     "https://mcp.example.test", "host-managed-token", &[],
//! ))?);
//! let server = ansi_ninep::Server::bind("/tmp/ansi-tools.sock")?;
//! server.add_actor("actor", "Read /tools/help")?;
//! for operation in McpTool::discover(client, runtime)? {
//!     let name = operation.descriptor().name.to_string();
//!     let service = JournaledService::for_session(
//!         format!("example/{name}"), "session".into(), "run".into(),
//!         "/tmp/ansi.sqlite".into(), Arc::new(operation),
//!     );
//!     server.add_service("actor", "example", &name, Arc::new(service))?;
//! }
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! This exposes `/tools/example/TOOL` in the actor view. Local validation checks
//! that arguments are an object; the MCP server validates its input schema.
//! Tool errors retain the complete MCP result with failed status. Explicit
//! cancellation stops local execution without promising remote cancellation;
//! retries of that invocation recover its retained outcome instead of replaying.
//! Dropping a filesystem read alone does not cancel execution.

use super::{Operation, Outcome, failure, poison};
use crate::mcp::client::{McpClient, Tool};
use serde_json::Value;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Executes a discovered tool on a shared connection and owned Tokio runtime.
pub struct McpTool {
    tool: Tool,
    client: Arc<McpClient>,
    runtime: tokio::runtime::Handle,
    _owner: Arc<dyn Send + Sync>,
}

impl McpTool {
    /// Discovers operations using an authenticated connection supplied by the host.
    ///
    /// Call from synchronous host code. The runtime must use Tokio's multithread
    /// scheduler so the connection stays driven between invocations. Mount only
    /// operations authorized for the receiving actor.
    ///
    /// # Errors
    /// Returns an error if discovery fails or the runtime cannot drive background work.
    pub fn discover(
        client: Arc<McpClient>,
        runtime: Arc<tokio::runtime::Runtime>,
    ) -> io::Result<Vec<Self>> {
        if runtime.handle().runtime_flavor() != tokio::runtime::RuntimeFlavor::MultiThread {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "MCP services require a multithread runtime",
            ));
        }
        let tools = runtime.block_on(client.list_tools()).map_err(poison)?;
        let mut operations = Vec::new();
        for tool in tools {
            operations.push(Self {
                tool,
                client: Arc::clone(&client),
                runtime: runtime.handle().clone(),
                _owner: runtime.clone(),
            });
        }
        Ok(operations)
    }

    pub(crate) fn shared(
        tool: Tool,
        client: Arc<McpClient>,
        runtime: tokio::runtime::Handle,
        owner: Arc<dyn Send + Sync>,
    ) -> Self {
        Self {
            tool,
            client,
            runtime,
            _owner: owner,
        }
    }

    /// Returns the unmodified MCP descriptor, including metadata and annotations.
    pub fn descriptor(&self) -> &Tool {
        &self.tool
    }
}

impl Operation for McpTool {
    fn help(&self) -> String {
        format!(
            "{}\n\n{}\n\nRead input.schema.json for arguments. Submit JSON through call. The result preserves the complete MCP response, including content, structuredContent, and isError.\n",
            self.tool.name,
            self.tool.description.as_deref().unwrap_or_default()
        )
    }

    fn schema(&self) -> Value {
        Value::Object(self.tool.input_schema.as_ref().clone())
    }

    fn validate(&self, input: &Value) -> io::Result<()> {
        if !input.is_object() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "MCP arguments must be a JSON object",
            ));
        }
        let schema = self.schema();
        if let Err(error) = ansi_action::validate_input(&schema, input) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, error.message));
        }
        Ok(())
    }

    fn execute(&self, input: Value, cancellation: Arc<AtomicBool>) -> io::Result<Outcome> {
        self.runtime.block_on(async {
            let cancelled = async {
                while !cancellation.load(Ordering::SeqCst) {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            };
            tokio::select! {
                biased;
                () = cancelled => Ok(Outcome::Cancelled(failure("cancelled", "Local execution stopped; remote completion is not confirmed. This invocation will not be replayed."))),
                result = self.client.call_tool(&self.tool.name, &input) => {
                    let result = match result {
                        Ok(result) => result,
                        Err(error) => return Ok(Outcome::Failed(failure(error.code.name(), &error.message))),
                    };
                    let failed = result.is_error == Some(true);
                    let result = serde_json::to_value(result)?;
                    if failed {
                        Ok(Outcome::Failed(result))
                    } else {
                        Ok(Outcome::Succeeded(result))
                    }
                }
            }
        })
    }
}
