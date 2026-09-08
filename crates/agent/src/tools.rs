//! Executes the native capabilities owned by one agent invocation.
//!
//! Workspace tools run through an [`Executor`] from `ansi-executor`; the web
//! tools stay here because they reach the network, not the workspace.

mod declarations;
mod web;

use std::collections::BTreeMap;
use std::path::PathBuf;

use ansi_executor::{Executor, LocalExecutor, ShellContext, SystemCommandRunner};
use serde_json::{Map, Value};

use crate::{AbortSignal, AgentError, CapabilityExecutor, CapabilityFuture, CapabilityInvocation};

pub use ansi_executor::{bounded_output, error_result};
pub use declarations::native_capabilities;
pub use web::{WebSearchClient, WebSearchConfig};

/// Executes native capabilities through one executor.
///
/// # Examples
///
/// ```
/// let executor = ansi_agent::NativeToolExecutor::default();
/// drop(executor);
/// ```
pub struct NativeToolExecutor<E = LocalExecutor<SystemCommandRunner>> {
    executor: E,
    web_search: Option<web::WebSearchClient>,
}

impl Default for NativeToolExecutor<LocalExecutor<SystemCommandRunner>> {
    fn default() -> Self {
        NativeToolExecutor::new(SystemCommandRunner)
    }
}

impl<C> NativeToolExecutor<LocalExecutor<C>> {
    /// Creates a local executor with one explicit subprocess boundary.
    ///
    /// # Examples
    ///
    /// ```
    /// let executor = ansi_agent::NativeToolExecutor::new(
    ///     ansi_agent::SystemCommandRunner,
    /// );
    /// drop(executor);
    /// ```
    pub fn new(commands: C) -> Self {
        NativeToolExecutor::with_executor(LocalExecutor::new(commands))
    }
}

impl<E> NativeToolExecutor<E> {
    /// Creates a tool executor over any workspace executor.
    ///
    /// # Examples
    ///
    /// ```
    /// let executor = ansi_agent::NativeToolExecutor::with_executor(
    ///     ansi_executor::LocalExecutor::default(),
    /// );
    /// drop(executor);
    /// ```
    pub fn with_executor(executor: E) -> Self {
        NativeToolExecutor {
            executor,
            web_search: None,
        }
    }

    /// Adds the Codex standalone web search client.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError`] when the HTTP client cannot start.
    pub fn with_web_search(mut self, config: WebSearchConfig) -> Result<Self, AgentError> {
        self.web_search = Some(web::WebSearchClient::new(config)?);
        Ok(self)
    }
}

impl<E> CapabilityExecutor for NativeToolExecutor<E>
where
    E: Executor,
{
    fn execute<'a>(
        &'a mut self,
        invocation: &'a CapabilityInvocation,
        abort: &'a dyn AbortSignal,
    ) -> CapabilityFuture<'a> {
        Box::pin(async move { self.execute_now(invocation, abort).await })
    }
}

impl<E> NativeToolExecutor<E>
where
    E: Executor,
{
    async fn execute_now(
        &mut self,
        invocation: &CapabilityInvocation,
        abort: &dyn AbortSignal,
    ) -> Result<Map<String, Value>, AgentError> {
        check_abort(abort)?;
        let base_directory = invocation
            .base_directory
            .as_deref()
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        let params = &invocation.params;
        let id = invocation.capability_id.as_str();
        if id == "zeta.read" {
            return Ok(self.executor.read(params, &base_directory));
        }
        if id == "zeta.write" {
            return Ok(self.executor.write(params, &base_directory));
        }
        if id == "zeta.ls" {
            return Ok(self.executor.list(params, &base_directory));
        }
        if id == "zeta.edit" {
            return Ok(self.executor.edit(params, &base_directory));
        }
        if id == "zeta.patch" {
            return Ok(self.executor.patch(params, &base_directory));
        }
        if id == "zeta.grep" {
            return tool_result(self.executor.grep(params, &base_directory, abort));
        }
        if id == "zeta.ast_grep" {
            return tool_result(self.executor.ast_grep(params, &base_directory, abort));
        }
        if id == "zeta.bash" {
            let context = ShellContext {
                event_id: invocation.event_id.clone(),
                environment: BTreeMap::new(),
                explicit_timeout: params.contains_key("timeout"),
            };
            return tool_result(self.executor.bash(params, &base_directory, &context, abort));
        }
        if id == "zeta.web_search" {
            let Some(web_search) = &self.web_search else {
                return Ok(error_result(
                    "web-search-unavailable",
                    "web search needs a Codex Responses model",
                ));
            };
            return web_search.execute(params, abort).await;
        }
        Ok(error_result(
            "unknown-native-tool",
            format!("unknown native capability: {id}"),
        ))
    }
}

fn tool_result(
    result: Result<Map<String, Value>, ansi_executor::ExecutionError>,
) -> Result<Map<String, Value>, AgentError> {
    result.map_err(|error| AgentError::tool(error.to_string()))
}

fn check_abort(abort: &dyn AbortSignal) -> Result<(), AgentError> {
    let Some(reason) = abort.reason() else {
        return Ok(());
    };
    Err(AgentError::tool(format!(
        "tool execution aborted: {reason}"
    )))
}

fn object(value: Value) -> Map<String, Value> {
    let Value::Object(value) = value else {
        unreachable!("tool result must be a JSON object")
    };
    value
}
