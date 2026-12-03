//! The model's one tool, `bash`, and the executor that runs it through a
//! [`CommandRunner`]. The web client stays here because the service's `web`
//! program reaches the network, not the workspace.

mod web;

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use ansi_executor::{BashLimits, CommandOutput, CommandRunner, ShellContext, SystemCommandRunner};
use serde_json::{Map, Value, json};

use crate::{
    AbortSignal, AgentError, Capability, CapabilityExecutor, CapabilityFuture,
    CapabilityInvocation, CommandHooks, DeliverySemantics, NoopCommandHooks, PreCommandDecision,
};

pub use ansi_executor::{bounded_output, error_result};
pub use web::{WebSearchClient, WebSearchConfig};

/// The `bash` tool as the model sees it, pinned to the default 600s schema ceiling.
///
/// # Examples
///
/// ```
/// let bash = ansi_agent::bash_capability();
/// assert_eq!(bash.id.as_str(), "ansi.bash");
/// assert_eq!(bash.id.model_name(), "bash");
/// ```
pub fn bash_capability() -> Capability {
    bash_capability_with_max_timeout(600.0)
}

/// The `bash` tool schema with a caller-selected maximum `timeout` in seconds
/// (clamped to `1.0..=86400.0`), allowing frontier models to wait synchronously
/// on long builds or experiments instead of polling.
pub fn bash_capability_with_max_timeout(max_timeout_seconds: f64) -> Capability {
    let maximum = max_timeout_seconds.clamp(1.0, 86_400.0);
    Capability {
        id: "ansi.bash".parse().expect("the bash id is valid"),
        description: "Execute a shell command.".to_owned(),
        input_schema: object(json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["command"],
            "properties": {
                "command": {"type": "string"},
                "timeout": {
                    "type": "number",
                    "minimum": 1,
                    "maximum": maximum,
                    "description": "Seconds before the command is killed (default 120).",
                },
            },
        })),
        delivery_semantics: Some(DeliverySemantics::UnsafeToRetry),
    }
}

/// Executes `bash` calls through one command runner.
///
/// # Examples
///
/// ```
/// let executor = ansi_agent::ShellExecutor::default();
/// drop(executor);
/// ```
pub struct ShellExecutor<C = SystemCommandRunner, H = NoopCommandHooks> {
    commands: C,
    limits: BashLimits,
    hooks: H,
}

impl Default for ShellExecutor<SystemCommandRunner, NoopCommandHooks> {
    fn default() -> Self {
        ShellExecutor::new(SystemCommandRunner)
    }
}

impl<C> ShellExecutor<C, NoopCommandHooks> {
    /// Creates an executor over one explicit shell boundary, such as a
    /// runner that adds an environment and records each command.
    ///
    /// # Examples
    ///
    /// ```
    /// let executor = ansi_agent::ShellExecutor::new(ansi_agent::SystemCommandRunner);
    /// drop(executor);
    /// ```
    pub fn new(commands: C) -> Self {
        ShellExecutor {
            commands,
            limits: BashLimits::default(),
            hooks: NoopCommandHooks,
        }
    }
}

impl<C, H> ShellExecutor<C, H> {
    /// Configures per-agent Bash execution and output capture limits.
    pub fn with_limits(mut self, limits: BashLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Attaches lifecycle hooks around shell command execution.
    pub fn with_hooks<H2: CommandHooks>(self, hooks: H2) -> ShellExecutor<C, H2> {
        ShellExecutor {
            commands: self.commands,
            limits: self.limits,
            hooks,
        }
    }
}

impl<C, H> CapabilityExecutor for ShellExecutor<C, H>
where
    C: CommandRunner,
    H: CommandHooks,
{
    fn execute<'a>(
        &'a mut self,
        invocation: &'a CapabilityInvocation,
        abort: &'a dyn AbortSignal,
    ) -> CapabilityFuture<'a> {
        Box::pin(async move { self.execute_now(invocation, abort) })
    }
}

impl<C, H> ShellExecutor<C, H>
where
    C: CommandRunner,
    H: CommandHooks,
{
    fn execute_now(
        &mut self,
        invocation: &CapabilityInvocation,
        abort: &dyn AbortSignal,
    ) -> Result<Map<String, Value>, AgentError> {
        check_abort(abort)?;
        if invocation.capability_id.as_str() != "ansi.bash" {
            return Ok(error_result(
                "unknown-native-tool",
                format!("unknown native capability: {}", invocation.capability_id),
            ));
        }
        let base_directory = invocation
            .base_directory
            .as_deref()
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        if let Some(command) = invocation.params.get("command").and_then(Value::as_str)
            && !command.trim().is_empty()
            && let PreCommandDecision::Block { reason } =
                self.hooks.pre_command(command, &base_directory, abort)?
        {
            return Ok(error_result("pre-command-blocked", reason));
        }
        let context = ShellContext {
            event_id: invocation.event_id.clone(),
            environment: BTreeMap::new(),
            explicit_timeout: invocation.params.contains_key("timeout"),
        };
        let mut runner = HookedCommandRunner {
            commands: &mut self.commands,
            hooks: &mut self.hooks,
        };
        ansi_executor::bash_with_limits(
            &invocation.params,
            &base_directory,
            &context,
            &mut runner,
            abort,
            &self.limits,
        )
        .map_err(|error| AgentError::tool(error.to_string()))
    }
}

struct HookedCommandRunner<'a, C, H> {
    commands: &'a mut C,
    hooks: &'a mut H,
}

impl<C, H> CommandRunner for HookedCommandRunner<'_, C, H>
where
    C: CommandRunner,
    H: CommandHooks,
{
    fn run_shell(
        &mut self,
        command: &str,
        base_directory: &Path,
        context: &ShellContext,
        timeout: Duration,
        abort: &dyn AbortSignal,
    ) -> io::Result<CommandOutput> {
        let mut output =
            self.commands
                .run_shell(command, base_directory, context, timeout, abort)?;
        self.hooks
            .post_command(command, base_directory, &mut output, abort)
            .map_err(|error| io::Error::other(error.to_string()))?;
        Ok(output)
    }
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
        unreachable!("the bash schema is an object")
    };
    value
}
