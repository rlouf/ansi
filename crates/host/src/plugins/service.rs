//! Owns installed-service credentials, shared connections, and native shell leases.
//!
//! A lease names its session's actor in the namespace by the lease's token,
//! on the private 9P socket, so a person's shell reaches the same journaled
//! objects the VM's mount does, with the token as its credential; releasing
//! the lease takes the name away.

#[path = "mounts.rs"]
mod mounts;
pub use mounts::{DiscoveredPlugins, MountedTool, UnavailablePlugin};

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ansi_journal::DraftEvent;
use ansi_plugin::{
    AuthKind, AuthSpec, ErrorCode, Grants, McpSpec, PluginError, PluginManifest, Source, StdioCwd,
};
use rmcp::transport::auth::AuthClient;

use serde_json::json;
use uuid::Uuid;

use super::credentials::{CredentialStore, ProviderKey};
use super::store::{InstalledPlugin, PluginStoreError, discover_plugins, workspace_plugins_dir};
use crate::mcp::McpPluginClient;

/// The environment variable naming the namespace socket a shell's lease is
/// good on.
pub const SOCKET_VARIABLE: &str = "ANSI_PLUGIN_SOCKET";

/// The environment variable carrying the shell's lease token, its name on
/// that socket.
pub const TOKEN_VARIABLE: &str = "ANSI_PLUGIN_TOKEN";

/// The journal fact recorded when a plugin call begins.
pub const CALL_STARTED_EVENT: &str = "ansi.plugin.call.started";
/// The journal fact recorded when a plugin call returns a result.
pub const CALL_COMPLETED_EVENT: &str = "ansi.plugin.call.completed";
/// The journal fact recorded when a plugin call fails.
pub const CALL_FAILED_EVENT: &str = "ansi.plugin.call.failed";
/// Roots are named by process and ordinal.
const ROOT_PREFIX: &str = "ansi-plugins-";
static NEXT_ROOT: AtomicU64 = AtomicU64::new(1);
const HTTP_TIMEOUT: Duration = Duration::from_secs(60);
const TOOL_CACHE_TTL: Duration = Duration::from_secs(300);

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
}

impl ServiceConfig {
    /// The configuration a host process uses: the per-user directories and
    /// this executable as the shim.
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
            shim_executable: std::env::current_exe()?,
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
    /// Web search mounted at `/tools/web/search`, with credentials kept on the host.
    pub web_search: Option<ansi_agent::WebSearchConfig>,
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

struct CachedTools {
    fetched_at: Instant,
    tools: Vec<crate::mcp::client::Tool>,
}

struct Connection {
    client: McpPluginClient,
    tools: tokio::sync::Mutex<Option<CachedTools>>,
}

impl Connection {
    fn new(client: McpPluginClient) -> Self {
        Self {
            client,
            tools: tokio::sync::Mutex::new(None),
        }
    }

    async fn list_tools(
        &self,
        force_refresh: bool,
    ) -> Result<(Vec<crate::mcp::client::Tool>, bool), crate::mcp::McpError> {
        let mut cache = self.tools.lock().await;
        if !force_refresh
            && let Some(cached) = cache.as_ref()
            && cached.fetched_at.elapsed() < TOOL_CACHE_TTL
        {
            return Ok((cached.tools.clone(), true));
        }
        let tools = self.client.protocol_client().list_tools().await?;
        *cache = Some(CachedTools {
            fetched_at: Instant::now(),
            tools: tools.clone(),
        });
        Ok((tools, false))
    }
}

struct Inner {
    config: ServiceConfig,
    root: PathBuf,
    leases: Mutex<BTreeMap<String, Leased>>,
    shim_dirs: Mutex<BTreeMap<String, PathBuf>>,
    namespaces: Mutex<BTreeMap<PathBuf, Arc<crate::services::namespace::Namespace>>>,
    connections: tokio::sync::Mutex<BTreeMap<String, Arc<Connection>>>,
    stopping: AtomicBool,
}

/// The plugin service of one host process.
///
/// Dropping it ends every lease and removes its shim directories.
pub struct PluginService {
    inner: Arc<Inner>,
    runtime: Option<Arc<RuntimeOwner>>,
}

struct RuntimeOwner(Option<tokio::runtime::Runtime>);
impl std::ops::Deref for RuntimeOwner {
    type Target = tokio::runtime::Runtime;
    fn deref(&self) -> &Self::Target {
        self.0.as_ref().expect("runtime is live until drop")
    }
}
impl Drop for RuntimeOwner {
    fn drop(&mut self) {
        if let Some(runtime) = self.0.take() {
            runtime.shutdown_background();
        }
    }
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
    /// Returns [`ServiceError`] when the directories or the runtime cannot
    /// be created.
    pub fn start(config: ServiceConfig) -> Result<Arc<Self>, ServiceError> {
        sweep_stale_roots(&config.runtime_dir);
        let ordinal = NEXT_ROOT.fetch_add(1, Ordering::SeqCst);
        let root = config
            .runtime_dir
            .join(format!("{ROOT_PREFIX}{}-{ordinal}", std::process::id()));
        fs::create_dir_all(&root)?;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("ansi-plugins")
            .enable_all()
            .build()?;
        let inner = Arc::new(Inner {
            config,
            root,
            leases: Mutex::new(BTreeMap::new()),
            shim_dirs: Mutex::new(BTreeMap::new()),
            namespaces: Mutex::default(),
            connections: tokio::sync::Mutex::new(BTreeMap::new()),
            stopping: AtomicBool::new(false),
        });
        Ok(Arc::new(PluginService {
            inner,
            runtime: Some(Arc::new(RuntimeOwner(Some(runtime)))),
        }))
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
        let namespace =
            crate::services::namespace::Namespace::shared(&request.tool_context.database)?;
        self.inner
            .namespaces
            .lock()
            .map_err(|error| io::Error::other(error.to_string()))?
            .insert(
                request.tool_context.database.clone(),
                Arc::clone(&namespace),
            );
        if request.tool_context.session != request.session_id {
            return Err(io::Error::other("tool context and lease session differ"));
        }
        if request.source == Source::Model || !namespace.has_services(&request.session_id)? {
            let discovered = self
                .discover_filesystem_tools(&request.grants, Source::Model, workspace)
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
    started: Mutex<Option<Arc<PluginService>>>,
}

impl LazyPluginService {
    /// Remembers where the service will live once it is needed.
    pub fn new(config: ServiceConfig) -> Self {
        LazyPluginService {
            config,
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
        let service = PluginService::start(self.config.clone())?;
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

fn process_is_dead(pid: i32) -> bool {
    match nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None) {
        Ok(()) => false,
        Err(nix::errno::Errno::ESRCH) => true,
        Err(_other) => false,
    }
}

impl Drop for PluginService {
    /// Stops from any thread, including one running another tokio runtime,
    /// which forbids waiting for this one to wind down.
    fn drop(&mut self) {
        self.inner.stopping.store(true, Ordering::SeqCst);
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
        if let Some(runtime) = self.runtime.take() {
            drop(runtime);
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
    fn installed_for_workspace(
        &self,
        workspace: Option<&Path>,
    ) -> Result<Vec<InstalledPlugin>, PluginStoreError> {
        installed_under(&self.config, workspace)
    }

    fn is_trusted_plugin(&self, plugin_dir: &Path) -> bool {
        let Some(root) = self.config.plugins_dir.as_deref() else {
            return false;
        };
        let root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let dir = fs::canonicalize(plugin_dir).unwrap_or_else(|_| plugin_dir.to_path_buf());
        dir.starts_with(&root)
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

    /// Lays out, once per grant set, the directory of symlinks a shell with
    /// those grants sees on its PATH.
    fn shim_dir(&self) -> io::Result<PathBuf> {
        let names = ["ansi-invoke"];
        let key = names.join(",");
        let mut dirs = self
            .shim_dirs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = dirs.get(&key) {
            return Ok(existing.clone());
        }
        let directory = self.root.join(format!("bin-{}", dirs.len()));
        fs::create_dir_all(&directory)?;
        for name in &names {
            std::os::unix::fs::symlink(&self.config.shim_executable, directory.join(name))?;
        }
        dirs.insert(key, directory.clone());
        Ok(directory)
    }

    async fn connection_for_plugin(
        &self,
        manifest: &PluginManifest,
        plugin_dir: &Path,
        workspace: Option<&Path>,
        trusted: bool,
    ) -> Result<(Arc<Connection>, String), PluginError> {
        let (Some(mcp), Some(auth)) = (&manifest.mcp, &manifest.auth) else {
            return Err(PluginError::new(
                ErrorCode::ConnectorUnavailable,
                format!("plugin {} has no MCP server", manifest.name),
            ));
        };

        let static_headers: Vec<(String, String)> = manifest
            .headers
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();

        match mcp {
            McpSpec::Stdio(stdio) => {
                if !trusted {
                    return Err(PluginError::new(
                        ErrorCode::PermissionDenied,
                        format!(
                            "{}: workspace stdio MCP plugins must be installed before running host commands; run: ansi plugins install {}",
                            manifest.name,
                            plugin_dir.display()
                        ),
                    ));
                }
                let cwd = match stdio.cwd {
                    StdioCwd::Workspace => workspace.unwrap_or(plugin_dir),
                    StdioCwd::Plugin => plugin_dir,
                };
                let mut env = Vec::new();
                for name in &stdio.env {
                    if let Ok(value) = std::env::var(name) {
                        env.push((name.clone(), value));
                    }
                }
                let env_fingerprint = ansi_substrate::hash_bytes(
                    env.iter()
                        .map(|(k, v)| format!("{k}={v}\0"))
                        .collect::<String>()
                        .as_bytes(),
                );
                let connection_key = format!(
                    "{}:stdio:{}:{}:{env_fingerprint}",
                    manifest.name,
                    manifest.content_address,
                    cwd.display()
                );
                if let Some(existing) = self.cached_connection(&connection_key).await {
                    return Ok((existing, connection_key));
                }
                let client =
                    McpPluginClient::connect_stdio(&stdio.command, &env, Some(cwd)).await?;
                let conn = self.insert_connection(connection_key.clone(), client).await;
                Ok((conn, connection_key))
            }
            McpSpec::Http(mcp_url) => match auth.kind {
                AuthKind::None => {
                    let connection_key = format!(
                        "{}:http:{mcp_url}:{}:none",
                        manifest.name, manifest.content_address
                    );
                    if let Some(existing) = self.cached_connection(&connection_key).await {
                        return Ok((existing, connection_key));
                    }
                    let client =
                        McpPluginClient::connect_unauthenticated(mcp_url, &static_headers).await?;
                    let conn = self.insert_connection(connection_key.clone(), client).await;
                    Ok((conn, connection_key))
                }
                AuthKind::Bearer => {
                    let token =
                        resolve_static_secret(manifest, auth, self.config.credentials.as_ref())?;
                    let token_hash = ansi_substrate::hash_bytes(token.as_bytes());
                    let connection_key = format!(
                        "{}:bearer:{mcp_url}:{}:{token_hash}",
                        manifest.name, manifest.content_address
                    );
                    if let Some(existing) = self.cached_connection(&connection_key).await {
                        return Ok((existing, connection_key));
                    }
                    let client = McpPluginClient::connect(mcp_url, &token, &static_headers).await?;
                    let conn = self.insert_connection(connection_key.clone(), client).await;
                    Ok((conn, connection_key))
                }
                AuthKind::Header => {
                    let secret =
                        resolve_static_secret(manifest, auth, self.config.credentials.as_ref())?;
                    let header_name = auth.header.as_deref().ok_or_else(|| {
                        PluginError::new(
                            ErrorCode::ConnectorUnavailable,
                            format!("{}: missing auth.header", manifest.name),
                        )
                    })?;
                    let prefix = auth.prefix.as_deref().unwrap_or("");
                    let header_value = format!("{prefix}{secret}");
                    let secret_hash = ansi_substrate::hash_bytes(header_value.as_bytes());
                    let connection_key = format!(
                        "{}:header:{mcp_url}:{}:{secret_hash}",
                        manifest.name, manifest.content_address
                    );
                    if let Some(existing) = self.cached_connection(&connection_key).await {
                        return Ok((existing, connection_key));
                    }
                    let mut headers = static_headers;
                    headers.push((header_name.to_owned(), header_value));
                    let client =
                        McpPluginClient::connect_unauthenticated(mcp_url, &headers).await?;
                    let conn = self.insert_connection(connection_key.clone(), client).await;
                    Ok((conn, connection_key))
                }
                AuthKind::Oauth2 => {
                    let credentials = self.config.credentials.as_ref().ok_or_else(|| {
                        PluginError::new(
                            ErrorCode::AuthenticationRequired,
                            "no credential store; HOME is not set",
                        )
                    })?;
                    let key = ProviderKey::of(auth.provider, mcp_url);
                    let account = credentials.resolve_account(manifest, &key, None)?;
                    let connection_key = format!(
                        "{}:oauth2:{mcp_url}:{}:{account}",
                        manifest.name, manifest.content_address
                    );
                    if let Some(existing) = self.cached_connection(&connection_key).await {
                        return Ok((existing, connection_key));
                    }
                    let manager = credentials
                        .manager(auth.provider, &key, &account, mcp_url)
                        .await?;
                    let http = reqwest::Client::builder()
                        .timeout(HTTP_TIMEOUT)
                        .build()
                        .map_err(|error| {
                            PluginError::new(ErrorCode::ConnectorUnavailable, error.to_string())
                        })?;
                    let authorized = AuthClient::new(http, manager);
                    let client =
                        McpPluginClient::connect_with(authorized, mcp_url, &static_headers).await?;
                    let conn = self.insert_connection(connection_key.clone(), client).await;
                    Ok((conn, connection_key))
                }
            },
        }
    }

    async fn cached_connection(&self, key: &str) -> Option<Arc<Connection>> {
        let connections = self.connections.lock().await;
        connections.get(key).map(Arc::clone)
    }

    async fn insert_connection(
        &self,
        connection_key: String,
        client: McpPluginClient,
    ) -> Arc<Connection> {
        let created = Arc::new(Connection::new(client));
        let mut connections = self.connections.lock().await;
        if let Some(existing) = connections.get(&connection_key) {
            let existing = Arc::clone(existing);
            drop(connections);
            if let Ok(conn) = Arc::try_unwrap(created) {
                conn.client.close().await;
            }
            return existing;
        }
        connections.insert(connection_key, Arc::clone(&created));
        created
    }

    /// Drops a connection whose server refused it or whose child exited, so
    /// the next call rebuilds it cleanly.
    async fn forget_key(&self, connection_key: &str, error: &PluginError) {
        let stale = match error.code {
            ErrorCode::AuthenticationRequired | ErrorCode::ConnectorUnavailable => true,
            ErrorCode::InvalidArguments
            | ErrorCode::PermissionDenied
            | ErrorCode::ApprovalRequired
            | ErrorCode::AuthorizationScopeRequired
            | ErrorCode::AccountAmbiguous
            | ErrorCode::NotFound
            | ErrorCode::RateLimited
            | ErrorCode::InvalidQuery
            | ErrorCode::ToolUnavailable
            | ErrorCode::OutputTruncated => false,
        };
        if !stale {
            return;
        }
        let mut connections = self.connections.lock().await;
        connections.remove(connection_key);
    }
}

fn resolve_static_secret(
    manifest: &PluginManifest,
    auth: &AuthSpec,
    credentials: Option<&CredentialStore>,
) -> Result<String, PluginError> {
    if let Some(env_name) = &auth.env
        && let Ok(value) = std::env::var(env_name)
    {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_owned());
        }
    }
    if let Some(store) = credentials {
        let stored = store.read_token(manifest.name.as_str()).map_err(|error| {
            PluginError::new(ErrorCode::ConnectorUnavailable, error.to_string())
        })?;
        if let Some(token) = stored {
            return Ok(token);
        }
    }
    let name = manifest.name.as_str();
    let kind_label = match auth.kind {
        AuthKind::Bearer => "a bearer token",
        AuthKind::Header => "an API key",
        AuthKind::Oauth2 | AuthKind::None => "credentials",
    };
    let hint = match &auth.env {
        Some(env_name) => {
            format!("set {env_name} or run: ansi plugins connect {name} --token <TOKEN>")
        }
        None => format!("run: ansi plugins connect {name} --token <TOKEN>"),
    };
    Err(PluginError::new(
        ErrorCode::AuthenticationRequired,
        format!("{name} requires {kind_label}; {hint}"),
    ))
}
