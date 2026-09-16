//! Composes a shared service namespace with VM shell execution.

mod tests;

use super::services::{Context, Operation, namespace::Namespace};
use super::shell_backend::ShellBackend;
use ansi_executor::{AbortSignal, CommandOutput};
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

pub(crate) struct Environment {
    shell: Arc<ShellBackend>,
    namespace: Arc<Namespace>,
}
impl Environment {
    pub(crate) fn from_environment(database: &Path) -> io::Result<Arc<Self>> {
        if super::shell_backend::controller_executable().is_none() {
            return Err(io::Error::other(
                "VM execution is required; start ANSI through the CLI to prepare the VM",
            ));
        }
        let namespace = Namespace::shared(database)?;
        let Some(shell) = ShellBackend::from_environment(namespace.server.socket().to_owned())?
        else {
            return Err(io::Error::other(
                "VM execution is required; start ANSI through the CLI to prepare the VM",
            ));
        };
        Ok(Arc::new(Self { shell, namespace }))
    }
    #[cfg(test)]
    pub(crate) fn for_test(database: &Path) -> Arc<Self> {
        let namespace = Namespace::shared(database).unwrap();
        let shell = Arc::new(ShellBackend::for_test(
            "/nonexistent-ansi-test-controller".into(),
            namespace.server.socket().to_owned(),
        ));
        Arc::new(Self { shell, namespace })
    }
    pub(super) fn terminal_binding(&self, id: &str) -> io::Result<(Arc<ShellBackend>, String)> {
        Ok((Arc::clone(&self.shell), self.namespace.resolve(id)?))
    }
    pub(super) fn configure_tool(
        &self,
        group: &str,
        name: &str,
        context: Context,
        operation: Option<Arc<dyn Operation>>,
    ) -> io::Result<()> {
        self.namespace
            .configure_tool(group, name, context, operation)
    }
    pub(super) fn configure_mcp(
        &self,
        context: Context,
        tools: Vec<super::plugins::service::MountedTool>,
    ) -> io::Result<()> {
        self.namespace.configure_mcp(context, tools)
    }
    pub(crate) fn run(
        &self,
        id: &str,
        directory: &Path,
        command: &str,
        timeout: Duration,
        abort: &dyn AbortSignal,
        started: &mut dyn FnMut() -> io::Result<()>,
    ) -> io::Result<CommandOutput> {
        self.shell.run(
            &self.namespace.binding(id)?,
            directory,
            command,
            timeout,
            abort,
            started,
        )
    }
}
