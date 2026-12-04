//! Composes a shared service namespace with VM shell execution.

mod tests;

use crate::services::{Context, Operation, namespace::Namespace};
use crate::shell_backend::ShellBackend;
use ansi_executor::{AbortSignal, CommandOutput};
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Prepares a session's 9P namespace (`/tools`, `/skills`, `/context`) before
/// opening a direct interactive PTY session via the terminal socket.
pub(crate) type DirectSessionPreparer = Arc<dyn Fn(&str, &Path) -> io::Result<()> + Send + Sync>;

pub(crate) struct Environment {
    shell: Arc<ShellBackend>,
    namespace: Arc<Namespace>,
    _llm_proxy: Option<crate::llm_proxy::LlmProxy>,
    direct_session_preparer: Mutex<Option<DirectSessionPreparer>>,
}
impl Environment {
    /// Configures mounted authored-agent directories visible under `id`'s `/agents/`.
    pub(crate) fn configure_agent_mounts(
        &self,
        id: &str,
        mounts: std::collections::BTreeMap<String, ansi_ninep::Entry>,
    ) -> io::Result<()> {
        self.namespace.configure_agent_mounts(id, mounts)
    }

    /// Mounts or updates the session's read-only `/skills` directory tree.
    pub(crate) fn configure_skills(
        &self,
        id: &str,
        skills: Vec<crate::services::skills::MountedSkill>,
    ) -> io::Result<()> {
        self.namespace.configure_skills(id, skills)
    }
    /// Mounts or updates the session's optional read-only `/agent/bin` executables.
    pub(crate) fn configure_bins(
        &self,
        id: &str,
        entries: std::collections::BTreeMap<String, Arc<[u8]>>,
    ) -> io::Result<()> {
        self.namespace.configure_bins(id, entries)
    }

    /// Mounts or unmounts the session's `/context/` directory depending on
    /// whether the active runner implements context virtual memory.
    pub(crate) fn configure_context(&self, id: &str, enabled: bool) -> io::Result<()> {
        self.namespace.configure_context(id, enabled)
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
        backend: crate::services::context::ContextBackend,
    ) -> io::Result<()> {
        self.namespace.set_context_backend(backend)
    }

    /// Loads durable context overlay state and active run metadata into a
    /// session's `/context/` namespace before a run starts.
    pub(crate) fn begin_context(
        &self,
        id: &str,
        state: ansi_agent::ContextState,
        meta: crate::services::context::ContextRunMeta,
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
        config: crate::services::events::EventRunConfig,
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
        if crate::shell_backend::controller_executable().is_none() {
            return Err(io::Error::other(
                "VM execution is required; start ANSI through the CLI to prepare the VM",
            ));
        }
        let namespace = Namespace::shared(database)?;
        let llm_config = crate::llm_proxy::LlmProxyConfig::from_environment();
        let llm_proxy = if llm_config.is_empty() {
            None
        } else {
            Some(crate::llm_proxy::LlmProxy::start(llm_config)?)
        };
        let llm_proxy_socket = llm_proxy.as_ref().map(|proxy| proxy.socket().to_path_buf());
        let Some(shell) =
            ShellBackend::from_environment(namespace.server.socket().to_owned(), llm_proxy_socket)?
        else {
            return Err(io::Error::other(
                "VM execution is required; start ANSI through the CLI to prepare the VM",
            ));
        };
        Ok(Arc::new(Self {
            shell,
            namespace,
            _llm_proxy: llm_proxy,
            direct_session_preparer: Mutex::new(None),
        }))
    }
    #[cfg(test)]
    pub(crate) fn for_test(database: &Path) -> Arc<Self> {
        let namespace = Namespace::shared(database).unwrap();
        let shell = Arc::new(ShellBackend::for_test(
            "/nonexistent-ansi-test-controller".into(),
            namespace.server.socket().to_owned(),
        ));
        Arc::new(Self {
            shell,
            namespace,
            _llm_proxy: None,
            direct_session_preparer: Mutex::new(None),
        })
    }
    /// Gives every session's actor the entries `mounts` names, such as `/agents`.
    pub(crate) fn mount_for_sessions(
        &self,
        mounts: crate::services::namespace::MountFactory,
    ) -> io::Result<()> {
        self.namespace.set_mounts(mounts)
    }
    pub(crate) fn terminal_binding(&self, id: &str) -> io::Result<(Arc<ShellBackend>, String)> {
        Ok((Arc::clone(&self.shell), self.namespace.resolve(id)?))
    }

    /// Registers a callback that prepares `/tools`, `/skills`, and `/context`
    /// for direct interactive PTY sessions opened via the terminal server.
    pub(crate) fn set_direct_session_preparer(
        &self,
        preparer: DirectSessionPreparer,
    ) -> io::Result<()> {
        let mut slot = self
            .direct_session_preparer
            .lock()
            .map_err(|_| io::Error::other("direct session preparer lock poisoned"))?;
        *slot = Some(preparer);
        Ok(())
    }

    /// Prepares the session namespace for a direct interactive PTY session.
    pub(crate) fn prepare_direct_session(&self, id: &str, workspace: &Path) -> io::Result<()> {
        let preparer = {
            let slot = self
                .direct_session_preparer
                .lock()
                .map_err(|_| io::Error::other("direct session preparer lock poisoned"))?;
            slot.clone()
        };
        if let Some(preparer) = preparer {
            preparer(id, workspace)
        } else {
            self.configure_context(id, false)
        }
    }

    /// Opens a direct PTY (or pre-warmed Bash) session in the VM for `id` with
    /// optional command and environment overrides, returning its actor binding.
    pub(crate) fn open_pty(
        &self,
        id: &str,
        directory: &Path,
        launch: crate::shell_backend::PtyLaunch,
    ) -> io::Result<String> {
        let binding = self.namespace.binding(id)?;
        self.shell.open_pty(&binding, directory, launch)?;
        Ok(binding)
    }

    /// Closes an open VM session for `id` when present.
    pub(crate) fn close_pty(&self, id: &str) -> io::Result<()> {
        let Ok(binding) = self.namespace.resolve(id) else {
            return Ok(());
        };
        self.shell.close_session(&binding)
    }
    pub(crate) fn configure_tool(
        &self,
        group: &str,
        name: &str,
        context: Context,
        operation: Option<Arc<dyn Operation>>,
    ) -> io::Result<()> {
        self.namespace
            .configure_tool(group, name, context, operation)
    }
    pub(crate) fn configure_mcp(
        &self,
        context: Context,
        tools: Vec<crate::plugins::service::MountedTool>,
    ) -> io::Result<()> {
        self.namespace.configure_mcp(context, tools)
    }
    pub(crate) fn configure_mcp_with_unavailable(
        &self,
        context: Context,
        tools: Vec<crate::plugins::service::MountedTool>,
        unavailable: Vec<crate::plugins::service::UnavailablePlugin>,
    ) -> io::Result<()> {
        self.namespace
            .configure_mcp_with_unavailable(context, tools, unavailable)
    }
    pub(crate) fn mounted_tool_groups(
        &self,
        id: &str,
    ) -> io::Result<Vec<(String, Option<String>)>> {
        self.namespace.mounted_tool_groups(id)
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

/// The actor name a session attaches as in this database's 9P namespace.
///
/// # Errors
///
/// Returns an error when the session has no shell in this runtime.
pub fn namespace_actor(database: &Path, session: &str) -> io::Result<String> {
    Namespace::shared(database)?.resolve(session)
}
