//! Owns installed-service credentials, shared connections, and native shell leases.
//!
//! A lease names its session's actor in the namespace by the lease's token,
//! on the private 9P socket, so a person's shell reaches the same journaled
//! objects the VM's mount does, with the token as its credential; releasing
//! the lease takes the name away.

#[path = "connections.rs"]
mod connections;
#[path = "mounts.rs"]
mod mounts;
use connections::Connection;
pub use mounts::{DiscoveredPlugins, MountedTool, UnavailablePlugin};

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use ansi_journal::DraftEvent;
use ansi_plugin::{Grants, Source};

use serde_json::json;
use uuid::Uuid;

use super::credentials::CredentialStore;
use super::store::{
    InstalledPlugin, PluginInventory, PluginStoreError, discover_plugin_inventory,
    discover_plugins, workspace_plugins_dir,
};

/// The environment variable naming the namespace socket a shell's lease is
/// good on.
pub use ansi_frontend::SOCKET_VARIABLE;

/// The environment variable carrying the shell's lease token, its name on
/// that socket.
pub use ansi_frontend::TOKEN_VARIABLE;

/// The journal fact recorded when a plugin call begins.
pub const CALL_STARTED_EVENT: &str = "ansi.plugin.call.started";
/// The journal fact recorded when a plugin call returns a result.
pub const CALL_COMPLETED_EVENT: &str = "ansi.plugin.call.completed";
/// The journal fact recorded when a plugin call fails.
pub const CALL_FAILED_EVENT: &str = "ansi.plugin.call.failed";
/// Roots are named by process and ordinal.
const ROOT_PREFIX: &str = "ansi-plugins-";
static NEXT_ROOT: AtomicU64 = AtomicU64::new(1);

/// Records the service's facts in a journal.
pub trait PluginJournal: Send + Sync {
    /// Records one fact under the given event id.
    ///
    /// # Errors
    ///
    /// Returns a message when the journal refused the fact.
    fn record(&self, event_id: &str, draft: &DraftEvent) -> Result<(), String>;
}

/// Where a service finds and keeps things.
#[derive(Clone, Debug)]
pub struct ServiceConfig {
    /// The installed plugins, read again for every lease.
    pub plugins_dir: Option<PathBuf>,
    /// The connected accounts.
    pub credentials: Option<CredentialStore>,
    /// Where the socket and the shim directories are created.
    pub runtime_dir: PathBuf,
    /// The executable the shim symlinks point at.
    pub shim_executable: PathBuf,
    /// The policy engine for callers that policies in `agents/` govern.
    /// Without one, such callers get no plugin tools.
    pub guard: Option<Arc<dyn crate::services::mcp::CallGuard>>,
}

impl ServiceConfig {
    /// The configuration a host process uses: the per-user directories,
    /// this executable as the shim, and the guard named with
    /// [`crate::configure_call_guard`], if any.
    ///
    /// # Errors
    ///
    /// Returns the error when the executable's path cannot be determined.
    pub fn for_this_process() -> io::Result<Self> {
        let home = std::env::var_os("HOME")
            .filter(|home| !home.is_empty())
            .map(PathBuf::from);
        Ok(ServiceConfig {
            plugins_dir: home.as_ref().map(|home| home.join(".ansi").join("plugins")),
            credentials: home
                .as_ref()
                .map(|home| CredentialStore::new(home.join(".ansi").join("credentials"))),
            runtime_dir: crate::runtime_services::runtime_dir(),
            shim_executable: {
                let executable = std::env::current_exe()?;
                if executable.file_name() == Some(std::ffi::OsStr::new("ansi-runtime")) {
                    executable.with_file_name("ansi")
                } else {
                    executable
                }
            },
            guard: crate::services::mcp::configured_call_guard(),
        })
    }
}

/// What a shell asks for: who it runs as and where its facts go.
#[derive(Clone)]
pub struct LeaseRequest {
    /// The session the calls belong to.
    pub session_id: String,
    /// Binds tool objects to the session journal and content store.
    pub tool_context: crate::services::Context,
    /// Who the calls come from.
    pub source: Source,
    /// The journal source label, such as `user` or `agent:worker`.
    pub source_label: String,
    /// The permission classes granted per plugin name.
    pub grants: BTreeMap<String, Grants>,
    /// The policies the calls must pass, outermost first. A person's shell
    /// is governed by the project's policy.
    pub policies: Vec<crate::project_revision::PolicySources>,
    /// Web search mounted at `/tools/web/search`, with credentials kept on the host.
    pub web_search: Option<crate::services::WebSearchConfig>,
    /// The journal event the shell runs under, if any.
    pub event_id: Option<String>,
    /// Where the shell's plugin facts are recorded.
    pub journal: Arc<dyn PluginJournal>,
}

/// A lease held for another process: the runtime writes the secret to a
/// private file and hands the file's path over, since secrets never travel
/// in protocol messages.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnedLease {
    /// The public name the owner releases the lease by.
    pub id: String,
    /// The owner-only file holding the socket, the token, and the shim
    /// directory as JSON.
    pub path: PathBuf,
}

struct Owner {
    id: String,
    pid: u32,
    path: PathBuf,
}

struct Leased {
    namespace: Arc<crate::services::namespace::Namespace>,
    owner: Option<Owner>,
}

/// What a shell receives: a token and the environment that carries it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShellLease {
    /// The token the service recognizes.
    pub token: String,
    /// The variables to set in the shell's environment.
    pub environment: BTreeMap<String, String>,
}

/// Why the service could not start.
#[derive(Debug)]
pub struct ServiceError {
    message: String,
}

impl fmt::Display for ServiceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ServiceError {}

impl From<io::Error> for ServiceError {
    fn from(error: io::Error) -> Self {
        ServiceError {
            message: error.to_string(),
        }
    }
}

struct Inner {
    config: ServiceConfig,
    root: PathBuf,
    leases: Mutex<BTreeMap<String, Leased>>,
    shim_dir: Mutex<Option<PathBuf>>,
    namespace: Option<Arc<crate::services::namespace::Namespace>>,
    namespaces: Mutex<BTreeMap<PathBuf, Arc<crate::services::namespace::Namespace>>>,
    connections: tokio::sync::Mutex<BTreeMap<String, Arc<Connection>>>,
}

/// The plugin service of one host process.
///
/// Dropping it ends every lease and removes its shim directories.
pub struct PluginService {
    inner: Arc<Inner>,
}

impl fmt::Debug for PluginService {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PluginService")
            .field("root", &self.inner.root)
            .finish_non_exhaustive()
    }
}

impl PluginService {
    /// Starts the service.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError`] when the directories or the shared I/O runtime
    /// cannot be created.
    pub fn start(config: ServiceConfig) -> Result<Arc<Self>, ServiceError> {
        Self::start_inner(config, None)
    }

    pub(crate) fn start_with_namespace(
        config: ServiceConfig,
        namespace: Arc<crate::services::namespace::Namespace>,
    ) -> Result<Arc<Self>, ServiceError> {
        Self::start_inner(config, Some(namespace))
    }

    fn start_inner(
        config: ServiceConfig,
        namespace: Option<Arc<crate::services::namespace::Namespace>>,
    ) -> Result<Arc<Self>, ServiceError> {
        sweep_stale_roots(&config.runtime_dir);
        let ordinal = NEXT_ROOT.fetch_add(1, Ordering::SeqCst);
        let root = config
            .runtime_dir
            .join(format!("{ROOT_PREFIX}{}-{ordinal}", std::process::id()));
        fs::create_dir_all(&root)?;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
        let _runtime = crate::io_runtime::io_runtime()?;
        let inner = Arc::new(Inner {
            config,
            root,
            leases: Mutex::new(BTreeMap::new()),
            shim_dir: Mutex::new(None),
            namespace,
            namespaces: Mutex::default(),
            connections: tokio::sync::Mutex::new(BTreeMap::new()),
        });
        Ok(Arc::new(PluginService { inner }))
    }

    /// Reads the installed plugins as they are now.
    ///
    /// # Errors
    ///
    /// Returns [`PluginStoreError`] when a manifest cannot be read.
    pub fn installed(&self) -> Result<Vec<InstalledPlugin>, PluginStoreError> {
        self.installed_for_workspace(None)
    }

    /// Reads plugins discovered in `<workspace>/plugins` (when supplied) ahead
    /// of the configured per-user plugin directory.
    ///
    /// # Errors
    ///
    /// Returns [`PluginStoreError`] when a directory cannot be listed or a
    /// manifest cannot be read or parsed.
    pub fn installed_for_workspace(
        &self,
        workspace: Option<&Path>,
    ) -> Result<Vec<InstalledPlugin>, PluginStoreError> {
        installed_under(&self.inner.config, workspace)
    }

    /// Issues a session-scoped lease and puts `ansi-invoke` on the shell's PATH.
    ///
    /// # Errors
    /// Returns an error if authentication, tool discovery, namespace setup, or
    /// creation of the helper directory fails.
    pub fn lease(self: &Arc<Self>, request: LeaseRequest) -> io::Result<ShellLease> {
        let (lease, _bin_dir, _socket) = self.issue(request, None, None)?;
        Ok(lease)
    }

    /// Issues a lease to a shell in another process, which reads the token
    /// from a file only its user can open. The lease ends when it is
    /// released by id or when the owning process is gone.
    ///
    /// # Errors
    ///
    /// As [`PluginService::lease`], and when the lease file cannot be
    /// written.
    pub fn lease_owned(
        self: &Arc<Self>,
        request: LeaseRequest,
        pid: u32,
    ) -> io::Result<OwnedLease> {
        self.lease_owned_for_workspace(request, pid, None)
    }

    /// Issues an owned lease discovering plugins in `<workspace>/plugins` ahead
    /// of the per-user plugin directory.
    ///
    /// # Errors
    ///
    /// As [`PluginService::lease_owned`].
    pub fn lease_owned_for_workspace(
        self: &Arc<Self>,
        request: LeaseRequest,
        pid: u32,
        workspace: Option<&Path>,
    ) -> io::Result<OwnedLease> {
        let id = Uuid::new_v4().simple().to_string();
        let path = self.inner.root.join(format!("lease-{id}.json"));
        let owner = Owner {
            id: id.clone(),
            pid,
            path: path.clone(),
        };
        let (lease, bin_dir, socket) = self.issue(request, Some(owner), workspace)?;
        let contents = json!({
            "socket": socket,
            "token": lease.token,
            "path": bin_dir,
        });
        let written = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .and_then(|mut file| {
                use std::io::Write as _;
                file.write_all(contents.to_string().as_bytes())
            });
        if let Err(error) = written {
            self.release(&lease.token);
            return Err(error);
        }
        Ok(OwnedLease { id, path })
    }

    fn issue(
        self: &Arc<Self>,
        request: LeaseRequest,
        owner: Option<Owner>,
        workspace: Option<&Path>,
    ) -> io::Result<(ShellLease, PathBuf, PathBuf)> {
        let namespace = if let Some(namespace) = &self.inner.namespace {
            Arc::clone(namespace)
        } else {
            let mut namespaces = self
                .inner
                .namespaces
                .lock()
                .map_err(|error| io::Error::other(error.to_string()))?;
            if let Some(existing) = namespaces.get(&request.tool_context.database) {
                Arc::clone(existing)
            } else {
                let created = crate::services::namespace::Namespace::new()?;
                namespaces.insert(request.tool_context.database.clone(), Arc::clone(&created));
                created
            }
        };
        if request.tool_context.session != request.session_id {
            return Err(io::Error::other("tool context and lease session differ"));
        }
        if request.source == Source::Model || !namespace.has_services(&request.session_id)? {
            let discovered = self
                .discover_governed_tools(
                    &request.grants,
                    request.source,
                    workspace,
                    &request.policies,
                )
                .map_err(io::Error::other)?;
            namespace.configure_mcp_with_unavailable(
                request.tool_context.clone(),
                discovered.tools,
                discovered.unavailable,
            )?;
            if let Some(config) = &request.web_search {
                namespace.configure_tool(
                    "web",
                    "search",
                    request.tool_context.clone(),
                    Some(Arc::new(crate::services::web::WebSearch::new(
                        config.clone(),
                    ))),
                )?;
            }
        }
        self.inner.sweep_dead_owners();
        let bin_dir = self.inner.shim_dir()?;
        let token = Uuid::new_v4().simple().to_string();
        // The token is the shell's name for its session's actor on the
        // private socket, and so its credential, as the guest's actor name
        // is the guest's.
        namespace
            .server
            .link_actor(&token, &namespace.binding(&request.session_id)?)?;
        let socket = namespace.server.socket().to_path_buf();
        let mut leases = self
            .inner
            .leases
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        leases.insert(token.clone(), Leased { owner, namespace });
        let mut environment = BTreeMap::new();
        let path = match std::env::var("PATH") {
            Ok(existing) if !existing.is_empty() => format!("{}:{existing}", bin_dir.display()),
            Ok(_) | Err(_) => bin_dir.display().to_string(),
        };
        environment.insert("PATH".to_owned(), path);
        environment.insert(SOCKET_VARIABLE.to_owned(), socket.display().to_string());
        environment.insert(TOKEN_VARIABLE.to_owned(), token.clone());
        Ok((ShellLease { token, environment }, bin_dir, socket))
    }

    /// Ends an owned lease by its public id and removes its file.
    pub fn release_owned(&self, id: &str) {
        let mut leases = self
            .inner
            .leases
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut token = None;
        for (candidate, leased) in leases.iter() {
            if leased.owner.as_ref().is_some_and(|owner| owner.id == id) {
                token = Some(candidate.clone());
                break;
            }
        }
        let Some(token) = token else {
            return;
        };
        end_lease(&token, leases.remove(&token));
    }

    /// Revokes a lease once its shell has returned.
    pub fn release(&self, token: &str) {
        let mut leases = self
            .inner
            .leases
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        end_lease(token, leases.remove(token));
    }
}

/// A service that binds its socket on the first lease.
///
/// A process that never runs a plugin, such as a one-shot prompt or a
/// test, then never pays for a socket, a runtime, or a listener thread.
pub struct LazyPluginService {
    config: ServiceConfig,
    namespace: Option<Arc<crate::services::namespace::Namespace>>,
    started: Mutex<Option<Arc<PluginService>>>,
}

impl LazyPluginService {
    /// Remembers where the service will live once it is needed.
    pub fn new(config: ServiceConfig) -> Self {
        LazyPluginService {
            config,
            namespace: None,
            started: Mutex::new(None),
        }
    }

    pub(crate) fn with_namespace(
        config: ServiceConfig,
        namespace: Arc<crate::services::namespace::Namespace>,
    ) -> Self {
        LazyPluginService {
            config,
            namespace: Some(namespace),
            started: Mutex::new(None),
        }
    }

    /// Reads the installed plugins without starting the service.
    ///
    /// # Errors
    ///
    /// Returns [`PluginStoreError`] when a manifest cannot be read.
    pub fn installed(&self) -> Result<Vec<InstalledPlugin>, PluginStoreError> {
        self.installed_for_workspace(None)
    }

    /// Reports whether `plugin_dir` lives inside the user's trusted installed
    /// plugins directory rather than an untrusted project workspace.
    pub(crate) fn is_trusted_plugin(&self, plugin_dir: &Path) -> bool {
        is_trusted_plugin_dir(&self.config, plugin_dir)
    }

    /// Reads plugins discovered in `<workspace>/plugins` (when supplied) ahead
    /// of the per-user plugin directory, without starting the service.
    ///
    /// # Errors
    ///
    /// Returns [`PluginStoreError`] when a manifest cannot be read.
    pub fn installed_for_workspace(
        &self,
        workspace: Option<&Path>,
    ) -> Result<Vec<InstalledPlugin>, PluginStoreError> {
        installed_under(&self.config, workspace)
    }

    /// Scans plugins across `<workspace>/plugins` (when supplied) and the
    /// per-user plugin directory without failing on individual invalid
    /// manifests.
    ///
    /// # Errors
    ///
    /// Returns [`PluginStoreError`] only when a search directory cannot be
    /// listed.
    pub fn inventory_for_workspace(
        &self,
        workspace: Option<&Path>,
    ) -> Result<PluginInventory, PluginStoreError> {
        inventory_under(&self.config, workspace)
    }

    /// Returns the running service, starting it the first time.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError`] when the service cannot start; the next
    /// call tries again.
    pub fn service(&self) -> Result<Arc<PluginService>, ServiceError> {
        let mut started = self
            .started
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(service) = &*started {
            return Ok(Arc::clone(service));
        }
        let service = match &self.namespace {
            Some(namespace) => {
                PluginService::start_with_namespace(self.config.clone(), Arc::clone(namespace))?
            }
            None => PluginService::start(self.config.clone())?,
        };
        *started = Some(Arc::clone(&service));
        Ok(service)
    }

    /// Returns the service if it has started.
    pub fn started(&self) -> Option<Arc<PluginService>> {
        self.started
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl fmt::Debug for LazyPluginService {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LazyPluginService")
            .field("started", &self.started().is_some())
            .finish_non_exhaustive()
    }
}

fn installed_under(
    config: &ServiceConfig,
    workspace: Option<&Path>,
) -> Result<Vec<InstalledPlugin>, PluginStoreError> {
    let workspace_dir = workspace.map(workspace_plugins_dir);
    let mut dirs: Vec<&Path> = Vec::new();
    if let Some(dir) = workspace_dir.as_deref() {
        dirs.push(dir);
    }
    if let Some(dir) = config.plugins_dir.as_deref() {
        dirs.push(dir);
    }
    discover_plugins(&dirs)
}

fn inventory_under(
    config: &ServiceConfig,
    workspace: Option<&Path>,
) -> Result<PluginInventory, PluginStoreError> {
    let workspace_dir = workspace.map(workspace_plugins_dir);
    let mut dirs: Vec<&Path> = Vec::new();
    if let Some(dir) = workspace_dir.as_deref() {
        dirs.push(dir);
    }
    if let Some(dir) = config.plugins_dir.as_deref() {
        dirs.push(dir);
    }
    discover_plugin_inventory(&dirs)
}

/// Removes the roots left by services whose process died without
/// dropping them, which a signal does. A root names its process, so a
/// live one is left alone, as is anything whose name does not parse.
fn sweep_stale_roots(runtime_dir: &Path) {
    let Ok(entries) = fs::read_dir(runtime_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(rest) = name.strip_prefix(ROOT_PREFIX) else {
            continue;
        };
        let Some((pid, _key)) = rest.split_once('-') else {
            continue;
        };
        let Ok(pid) = pid.parse::<i32>() else {
            continue;
        };
        if process_is_dead(pid) {
            let _removed = fs::remove_dir_all(entry.path());
        }
    }
}

fn is_trusted_plugin_dir(config: &ServiceConfig, plugin_dir: &Path) -> bool {
    let Some(root) = config.plugins_dir.as_deref() else {
        return false;
    };
    let root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let dir = fs::canonicalize(plugin_dir).unwrap_or_else(|_| plugin_dir.to_path_buf());
    dir.starts_with(&root)
}

fn process_is_dead(pid: i32) -> bool {
    match nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None) {
        Ok(()) => false,
        Err(nix::errno::Errno::ESRCH) => true,
        Err(_other) => false,
    }
}

impl Drop for PluginService {
    fn drop(&mut self) {
        let tokens: Vec<String> = self
            .inner
            .leases
            .lock()
            .map(|leases| leases.keys().cloned().collect())
            .unwrap_or_default();
        for token in tokens {
            self.release(&token);
        }
        if let Ok(mut connections) = self.inner.connections.try_lock() {
            connections.clear();
        }
        let _removed = fs::remove_dir_all(&self.inner.root);
    }
}

/// Ends a lease that has been taken out of the table: its name at the
/// namespace root goes, and an owned lease's file with it.
fn end_lease(token: &str, leased: Option<Leased>) {
    let Some(leased) = leased else {
        return;
    };
    leased.namespace.server.unlink_actor(token);
    if let Some(owner) = leased.owner {
        let _removed = fs::remove_file(owner.path);
    }
}

impl Inner {
    fn inventory_for_workspace(
        &self,
        workspace: Option<&Path>,
    ) -> Result<PluginInventory, PluginStoreError> {
        inventory_under(&self.config, workspace)
    }

    fn is_trusted_plugin(&self, plugin_dir: &Path) -> bool {
        is_trusted_plugin_dir(&self.config, plugin_dir)
    }

    /// Ends the leases of owners that are no longer running, which a shell
    /// killed without its exit hook leaves behind.
    fn sweep_dead_owners(&self) {
        let mut leases = self
            .leases
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut dead = Vec::new();
        for (token, leased) in leases.iter() {
            if let Some(owner) = &leased.owner
                && process_is_dead(i32::try_from(owner.pid).unwrap_or(i32::MAX))
            {
                dead.push(token.clone());
            }
        }
        for token in dead {
            end_lease(&token, leases.remove(&token));
        }
    }

    /// Lays out, once per service, the directory containing the `ansi-invoke`
    /// symlink that leased shells receive on their PATH.
    fn shim_dir(&self) -> io::Result<PathBuf> {
        let mut cached = self
            .shim_dir
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = cached.as_ref() {
            return Ok(existing.clone());
        }
        let directory = self.root.join("bin");
        fs::create_dir_all(&directory)?;
        std::os::unix::fs::symlink(&self.config.shim_executable, directory.join("ansi-invoke"))?;
        *cached = Some(directory.clone());
        Ok(directory)
    }
}
