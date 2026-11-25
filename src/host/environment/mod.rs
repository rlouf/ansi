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
    /// Mounts or updates the session's optional read-only `/agent/bin` executables.
    pub(crate) fn configure_bins(
        &self,
        id: &str,
        entries: std::collections::BTreeMap<String, Arc<[u8]>>,
    ) -> io::Result<()> {
        self.namespace.configure_bins(id, entries)
    }

    /// Publishes the prepared context inside the named session's namespace.
    pub(crate) fn publish_context(
        &self,
        id: &str,
        prompt: &ansi_agent::PromptBuild,
        invocation: &ansi_agent::AgentInvocation,
    ) -> io::Result<()> {
        self.namespace.publish_context(id, prompt, invocation)
    }

    /// Connects session `/context/` views to the runtime actor mailbox and
    /// read-only journal reader pool.
    pub(crate) fn set_context_backend(
        &self,
        backend: super::services::context::ContextBackend,
    ) -> io::Result<()> {
        self.namespace.set_context_backend(backend)
    }

    /// Loads durable context overlay state and active run metadata into a
    /// session's `/context/` namespace before a run starts.
    pub(crate) fn begin_context(
        &self,
        id: &str,
        state: ansi_agent::ContextState,
        meta: super::services::context::ContextRunMeta,
    ) -> io::Result<()> {
        self.namespace.begin_context(id, state, meta)
    }

    /// Reads the latest active compactions and agent pins for a session.
    pub(crate) fn context_state(&self, id: &str) -> io::Result<ansi_agent::ContextState> {
        self.namespace.context_state(id)
    }

    /// Configures the triggering event and publishable schemas for the session's
    /// `/events/` directory and clears prior staged proposals.
    pub(crate) fn begin_events(
        &self,
        id: &str,
        config: super::services::events::EventRunConfig,
    ) -> io::Result<()> {
        self.namespace.begin_events(id, config)
    }

    /// Drains staged `/events/` controls for atomic commit after turn and
    /// workspace landing succeed.
    pub(crate) fn take_staged_events(
        &self,
        id: &str,
    ) -> io::Result<Vec<ansi_dispatch::AttemptControl>> {
        self.namespace.take_staged_events(id)
    }

    /// Drops staged `/events/` controls when a turn fails, cancels, or conflicts.
    pub(crate) fn clear_events(&self, id: &str) -> io::Result<()> {
        self.namespace.clear_events(id)
    }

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
    /// Gives every session's actor the entries `mounts` names, such as `/agents`.
    pub(crate) fn mount_for_sessions(
        &self,
        mounts: super::services::namespace::MountFactory,
    ) -> io::Result<()> {
        self.namespace.set_mounts(mounts)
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

/// The Unix socket serving this database's 9P namespace, for a client in
/// this process that wants the same view a session's shell has.
///
/// # Errors
///
/// Returns an error when the namespace cannot be opened.
pub fn namespace_socket(database: &Path) -> io::Result<std::path::PathBuf> {
    Ok(Namespace::shared(database)?.server.socket().to_path_buf())
}

/// Serves this database's namespace at `path` for clients that attach by
/// session id; the socket lives as long as the returned listener.
///
/// # Errors
///
/// Returns an error when the namespace cannot be opened or the socket bound.
pub fn serve_namespace(database: &Path, path: &Path) -> io::Result<ansi_ninep::Listener> {
    Namespace::shared(database)?.serve(path)
}

/// Mounts `entries` at the root of this database's namespace, for clients
/// attached through the named socket; a mount of the same name is replaced.
///
/// # Errors
///
/// Returns an error when the namespace cannot be opened or a name is invalid.
pub fn mount_root(database: &Path, entries: Vec<(String, ansi_ninep::Entry)>) -> io::Result<()> {
    let namespace = Namespace::shared(database)?;
    for (name, entry) in entries {
        namespace.server.mount_root(&name, entry)?;
    }
    Ok(())
}

/// Mounts read-only `/agent/evidence` files on one session's actor in this
/// database's shared 9P namespace (used by `ansi learn`).
///
/// # Errors
///
/// Returns an error when the namespace cannot be opened or mounted.
pub fn configure_session_evidence(
    database: &Path,
    session: &str,
    files: std::collections::BTreeMap<String, Arc<[u8]>>,
) -> io::Result<()> {
    Namespace::shared(database)?.configure_evidence(session, files)
}

/// The actor name a session attaches as in this database's 9P namespace.
///
/// # Errors
///
/// Returns an error when the session has no shell in this runtime.
pub fn namespace_actor(database: &Path, session: &str) -> io::Result<String> {
    Namespace::shared(database)?.resolve(session)
}
