//! Adapts discovered MCP tools to the shared journaled operation interface.
//!
//! The host selects authorized tools and supplies an authenticated connection.
//! Mounting uses the same [`super::ActionBroker`] as native web search:
//!
//! ```no_run
//! use ansi_host::services::{ActionBroker, Context, mcp::McpTool};
//! use ansi_ninep::ActionId;
//! use std::sync::Arc;
//!
//! let runtime = Arc::new(tokio::runtime::Runtime::new()?);
//! let client = Arc::new(runtime.block_on(ansi_host::mcp::client::McpClient::connect(
//!     "https://mcp.example.test", "host-managed-token", &[],
//! ))?);
//! let broker = Arc::new(ActionBroker::new());
//! let ctx = Context::new("session".into(), "run".into(), "/tmp/ansi.sqlite".into());
//! for operation in McpTool::discover(client, runtime)? {
//!     let name = operation.descriptor().name.to_string();
//!     let id = ActionId::new("example", &name)?;
//!     let _action = broker.wrap_operation(
//!         id, Some("read".into()), None, ctx.clone(), Arc::new(operation),
//!     );
//! }
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! This exposes `/tools/example/TOOL` and `/.actions/example/TOOL` in the actor
//! view. Schema validation runs once at [`super::ActionBroker`] admission.
//! Installed plugins may veto dispatch or withhold the result before journaling.
//! When policies in `agents/` govern the caller, the runtime's guard decides
//! last before dispatch and hears how every permitted call ended.
//! Admitted tool errors retain the complete MCP result with failed status.
//! Explicit cancellation stops local execution without promising remote cancellation;
//! retries of that invocation recover its retained outcome instead of replaying.
//! Dropping a filesystem read alone does not cancel execution.

mod guard;
mod hooks;

pub use crate::mcp::client::Caller;
use guard::Permitted;
pub(crate) use guard::configured_call_guard;
pub use guard::{
    CallGuard, CallOutcome, CallPolicy, Denial, DenialCode, GuardAlreadyConfigured, GuardError,
    GuardedCall, Permit, PolicyLayer, PolicySource, PolicyTool, configure_call_guard,
};
use hooks::Call;
pub(crate) use hooks::Policy;

use super::{Context, Operation, Outcome, failure, poison};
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
    policy: Option<Arc<Policy>>,
    guard: Option<Governed>,
    _owner: Option<Arc<tokio::runtime::Runtime>>,
}

/// The policies that govern a mounted tool's caller, and the plugin the
/// tool is served by, which is how those policies name it.
#[derive(Clone)]
pub(crate) struct Governed {
    pub(crate) plugin: Arc<str>,
    pub(crate) policy: Arc<dyn CallPolicy>,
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
                policy: None,
                guard: None,
                _owner: Some(runtime.clone()),
            });
        }
        Ok(operations)
    }

    pub(crate) fn shared(
        tool: Tool,
        client: Arc<McpClient>,
        runtime: tokio::runtime::Handle,
        policy: Option<Arc<Policy>>,
        guard: Option<Governed>,
    ) -> Self {
        Self {
            tool,
            client,
            runtime,
            policy,
            guard,
            _owner: None,
        }
    }

    /// Returns the unmodified MCP descriptor, including metadata and annotations.
    pub fn descriptor(&self) -> &Tool {
        &self.tool
    }
}

impl Operation for McpTool {
    fn help(&self) -> String {
        match self.tool.description.as_deref() {
            Some(desc) if !desc.trim().is_empty() => format!("{}\n", desc.trim()),
            _ => format!("{}\n", self.tool.name),
        }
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
        Ok(())
    }

    fn execute(&self, input: Value, cancellation: Arc<AtomicBool>) -> io::Result<Outcome> {
        self.call(input, cancellation, None)
    }

    /// Calls the tool for the session `ctx` is bound to, naming its caller
    /// to the server.
    fn execute_for(
        &self,
        ctx: &Context,
        input: Value,
        cancellation: Arc<AtomicBool>,
    ) -> io::Result<Outcome> {
        self.call(input, cancellation, Some(ctx))
    }
}

impl McpTool {
    fn call(
        &self,
        input: Value,
        cancellation: Arc<AtomicBool>,
        ctx: Option<&Context>,
    ) -> io::Result<Outcome> {
        let caller = ctx.map(Context::caller);
        self.runtime.block_on(async {
            let cancelled = async {
                while !cancellation.load(Ordering::SeqCst) {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            };
            tokio::select! {
                biased;
                () = cancelled => Ok(Outcome::Cancelled(failure("cancelled", "Local execution stopped; remote completion is not confirmed. This invocation will not be replayed."))),
                outcome = self.invoke(input, caller.as_ref(), ctx) => outcome,
            }
        })
    }

    async fn invoke(
        &self,
        mut input: Value,
        caller: Option<&Caller>,
        ctx: Option<&Context>,
    ) -> io::Result<Outcome> {
        // Match McpClient::call_tool_as. Only the host can supply caller metadata.
        if let Some(args) = input.as_object_mut() {
            args.remove("_meta");
        }
        let call = Call {
            tool: &self.tool.name,
            arguments: &input,
            caller,
        };
        let context = if let Some(policy) = &self.policy {
            match policy.check(&call, &Value::Null, None).await {
                Ok(context) => context,
                Err(denial) => return Ok(denial),
            }
        } else {
            Value::Null
        };
        // The guard decides last: a call it permits is a call that is sent,
        // so what it remembers of this call matches what the server saw.
        let permitted = match &self.guard {
            Some(governed) => {
                let guarded = GuardedCall {
                    plugin: &governed.plugin,
                    tool: call.tool,
                    arguments: call.arguments,
                    caller,
                    store: ctx.map(|ctx| ctx.database.as_path()),
                };
                // The journal names the decision with the action's outcome.
                let note = |decision: &str, record: Option<&Value>| {
                    if let Some(ctx) = ctx {
                        let mut decided = serde_json::json!({"decision": decision});
                        if let Some(record) = record {
                            decided["record"] = record.clone();
                        }
                        ctx.note_decision(decided);
                    }
                };
                match Permitted::ask(governed.policy.as_ref(), guarded) {
                    Ok(permitted) => {
                        note("permitted", permitted.record());
                        Some(permitted)
                    }
                    Err(denial) => {
                        note(denial.code.name(), denial.record.as_ref());
                        return Ok(denial.into_outcome());
                    }
                }
            }
            None => None,
        };
        let result = match self
            .client
            .call_tool_as(call.tool, call.arguments, caller)
            .await
        {
            Ok(result) => result,
            Err(error) => {
                // Dropping the permit tells the guard the outcome is unknown.
                drop(permitted);
                // Transport failures have no MCP result to inspect. Do not
                // release remote diagnostics past an after-call policy.
                let message = if self
                    .policy
                    .as_ref()
                    .is_some_and(|p| p.hooks.after_call.is_some())
                {
                    "MCP request failed before a result was available."
                } else {
                    &error.message
                };
                return Ok(Outcome::Failed(failure(error.code.name(), message)));
            }
        };
        let failed = result.is_error == Some(true);
        let result = serde_json::to_value(result)?;
        // The guard hears what happened even when a hook withholds it below.
        if let Some(permitted) = permitted {
            permitted.report(if failed {
                CallOutcome::ToolError(&result)
            } else {
                CallOutcome::Returned(&result)
            });
        }
        if let Some(policy) = &self.policy
            && let Err(denial) = policy.check(&call, &context, Some(&result)).await
        {
            return Ok(denial);
        }
        if failed {
            Ok(Outcome::Failed(result))
        } else {
            Ok(Outcome::Succeeded(result))
        }
    }
}
