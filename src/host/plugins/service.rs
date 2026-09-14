//! Owns installed-service credentials, shared connections, and native shell leases.
//! Filesystem operations use the same journaled objects as the VM's 9P mount.

#[path = "mounts.rs"]
mod mounts;
pub use mounts::MountedTool;

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use ansi_agent::{AbortReason, AbortSignal, WebSearchClient};
use ansi_journal::DraftEvent;
use ansi_plugin::{ErrorCode, Grants, PluginError, PluginManifest, Source};
use clap::{Parser, Subcommand};
use rmcp::transport::auth::AuthClient;

use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::credentials::{CredentialStore, ProviderKey};
use super::protocol::{
    InvokeReply, InvokeRequest, SOCKET_VARIABLE, TOKEN_VARIABLE, read_request, write_failure,
    write_reply,
};
use super::store::{InstalledPlugin, PluginStoreError, installed_plugins};
use crate::host::mcp::McpClient;

/// The journal fact recorded when a plugin call begins.
pub const CALL_STARTED_EVENT: &str = "ansi.plugin.call.started";
/// The journal fact recorded when a plugin call returns a result.
pub const CALL_COMPLETED_EVENT: &str = "ansi.plugin.call.completed";
/// The journal fact recorded when a plugin call fails.
pub const CALL_FAILED_EVENT: &str = "ansi.plugin.call.failed";
/// The journal fact recorded when a web call begins.
pub const WEB_STARTED_EVENT: &str = "ansi.web.call.started";
/// The journal fact recorded when a web call returns a result.
pub const WEB_COMPLETED_EVENT: &str = "ansi.web.call.completed";
/// The journal fact recorded when a web call fails.
pub const WEB_FAILED_EVENT: &str = "ansi.web.call.failed";
/// The built-in program a shell with web access finds on its PATH.
const WEB_PROGRAM: &str = "web";
const WEB_CAPABILITY: &str = "zeta.web_search";

/// Roots are named by process and ordinal, which keeps the socket path
/// short enough for a Unix socket even under a long temporary directory.
const ROOT_PREFIX: &str = "ansi-plugins-";
static NEXT_ROOT: AtomicU64 = AtomicU64::new(1);
const HTTP_TIMEOUT: Duration = Duration::from_secs(60);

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
            runtime_dir: crate::host::runtime_services::runtime_dir(),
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
    pub tool_context: crate::host::services::Context,
    /// Who the calls come from.
    pub source: Source,
    /// The journal source label, such as `user` or `agent:worker`.
    pub source_label: String,
    /// The permission classes granted per plugin name.
    pub grants: BTreeMap<String, Grants>,
    /// Web access served as the `web` program, its credentials kept here
    /// rather than in the shell.
    pub web_search: Option<ansi_agent::WebSearchConfig>,
    /// The journal event the shell runs under, if any.
    pub event_id: Option<String>,
    /// Where the shell's plugin facts are recorded.
    pub journal: Arc<dyn PluginJournal>,
}

#[derive(Debug, Parser)]
#[command(
    name = "web",
    about = "Search and read the web through this shell's enabled capability"
)]
struct WebArgs {
    #[command(subcommand)]
    command: WebCommand,
    #[arg(long, global = true, default_value_t = 10, value_parser = clap::value_parser!(u8).range(1..=20))]
    limit: u8,
}

#[derive(Debug, Subcommand)]
enum WebCommand {
    #[command(about = "Search the web through this shell's enabled search capability")]
    Search {
        query: String,
        #[arg(long = "domain")]
        domains: Vec<String>,
        #[arg(long)]
        recency: Option<u64>,
    },
    #[command(about = "Read a web page")]
    Open {
        url: String,
        #[arg(long)]
        line: Option<u64>,
    },
    #[command(about = "Find text in a web page")]
    Find { url: String, pattern: String },
}

impl WebArgs {
    fn params(self) -> Map<String, Value> {
        let Self { command, limit } = self;
        let mut params = Map::new();
        params.insert("limit".to_owned(), Value::from(limit));
        match command {
            WebCommand::Search {
                query,
                domains,
                recency,
            } => {
                params.insert("query".to_owned(), Value::String(query));
                if !domains.is_empty() {
                    params.insert("domains".to_owned(), json!(domains));
                }
                if let Some(recency) = recency {
                    params.insert("recency".to_owned(), Value::from(recency));
                }
            }
            WebCommand::Open { url, line } => {
                params.insert("url".to_owned(), Value::String(url));
                if let Some(line) = line {
                    params.insert("line".to_owned(), Value::from(line));
                }
            }
            WebCommand::Find { url, pattern } => {
                params.insert("url".to_owned(), Value::String(url));
                params.insert("pattern".to_owned(), Value::String(pattern));
            }
        }
        params
    }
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
    request: LeaseRequest,
    namespace: Arc<crate::host::services::namespace::Namespace>,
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

struct Connection {
    client: McpClient,
}

struct Inner {
    config: ServiceConfig,
    root: PathBuf,
    socket_path: PathBuf,
    leases: Mutex<BTreeMap<String, Leased>>,
    shim_dirs: Mutex<BTreeMap<String, PathBuf>>,
    namespaces: Mutex<BTreeMap<PathBuf, Arc<crate::host::services::namespace::Namespace>>>,
    connections: tokio::sync::Mutex<BTreeMap<String, Arc<Connection>>>,
    stopping: AtomicBool,
}

/// The plugin service of one host process.
///
/// Dropping it stops the listener and removes its socket and shim
/// directories.
pub struct PluginService {
    inner: Arc<Inner>,
    runtime: Option<Arc<RuntimeOwner>>,
    listener: Option<thread::JoinHandle<()>>,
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
            .field("socket_path", &self.inner.socket_path)
            .finish_non_exhaustive()
    }
}

impl PluginService {
    /// Binds the socket and starts serving.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError`] when the directories, the socket, or the
    /// runtime cannot be created.
    pub fn start(config: ServiceConfig) -> Result<Arc<Self>, ServiceError> {
        sweep_stale_roots(&config.runtime_dir);
        let ordinal = NEXT_ROOT.fetch_add(1, Ordering::SeqCst);
        let root = config
            .runtime_dir
            .join(format!("{ROOT_PREFIX}{}-{ordinal}", std::process::id()));
        fs::create_dir_all(&root)?;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
        let socket_path = root.join("service.sock");
        let _stale = fs::remove_file(&socket_path);
        let listener = UnixListener::bind(&socket_path)?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("ansi-plugins")
            .enable_all()
            .build()?;
        let inner = Arc::new(Inner {
            config,
            root,
            socket_path,
            leases: Mutex::new(BTreeMap::new()),
            shim_dirs: Mutex::new(BTreeMap::new()),
            namespaces: Mutex::default(),
            connections: tokio::sync::Mutex::new(BTreeMap::new()),
            stopping: AtomicBool::new(false),
        });
        let serving = Arc::clone(&inner);
        let handle = runtime.handle().clone();
        let thread = thread::Builder::new()
            .name("ansi-plugin-listener".to_owned())
            .spawn(move || serve(serving, handle, listener))?;
        Ok(Arc::new(PluginService {
            inner,
            runtime: Some(Arc::new(RuntimeOwner(Some(runtime)))),
            listener: Some(thread),
        }))
    }

    /// Returns the socket the shim connects to.
    pub fn socket_path(&self) -> &Path {
        &self.inner.socket_path
    }

    /// Reads the installed plugins as they are now.
    ///
    /// # Errors
    ///
    /// Returns [`PluginStoreError`] when a manifest cannot be read.
    pub fn installed(&self) -> Result<Vec<InstalledPlugin>, PluginStoreError> {
        installed_under(&self.inner.config)
    }

    /// Issues a session-scoped lease and puts call on the shell's PATH.
    ///
    /// # Errors
    /// Returns an error if authentication, tool discovery, namespace setup, or
    /// creation of the helper directory fails.
    pub fn lease(self: &Arc<Self>, request: LeaseRequest) -> io::Result<ShellLease> {
        let (lease, _bin_dir) = self.issue(request, None)?;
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
        let id = Uuid::new_v4().simple().to_string();
        let path = self.inner.root.join(format!("lease-{id}.json"));
        let owner = Owner {
            id: id.clone(),
            pid,
            path: path.clone(),
        };
        let (lease, bin_dir) = self.issue(request, Some(owner))?;
        let contents = json!({
            "socket": self.inner.socket_path,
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
    ) -> io::Result<(ShellLease, PathBuf)> {
        if request.web_search.is_some() && request.grants.contains_key(WEB_PROGRAM) {
            return Err(io::Error::other(
                "plugin web conflicts with built-in web access",
            ));
        }
        let namespace =
            crate::host::services::namespace::Namespace::shared(&request.tool_context.database)?;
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
            let tools = self
                .filesystem_tools(&request.grants, Source::Model)
                .map_err(io::Error::other)?;
            namespace.configure_mcp(request.tool_context.clone(), tools)?;
            if let Some(config) = &request.web_search {
                namespace.configure_tool(
                    "web",
                    "search",
                    request.tool_context.clone(),
                    Some(Arc::new(crate::host::services::web::WebSearch::new(
                        config.clone(),
                    ))),
                )?;
            }
        }
        self.inner.sweep_dead_owners();
        let bin_dir = self
            .inner
            .shim_dir(&request.grants, request.web_search.is_some())?;
        let token = Uuid::new_v4().simple().to_string();
        let mut leases = self
            .inner
            .leases
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        leases.insert(
            token.clone(),
            Leased {
                request,
                owner,
                namespace,
            },
        );
        let mut environment = BTreeMap::new();
        let path = match std::env::var("PATH") {
            Ok(existing) if !existing.is_empty() => format!("{}:{existing}", bin_dir.display()),
            Ok(_) | Err(_) => bin_dir.display().to_string(),
        };
        environment.insert("PATH".to_owned(), path);
        environment.insert(
            SOCKET_VARIABLE.to_owned(),
            self.inner.socket_path.display().to_string(),
        );
        environment.insert(TOKEN_VARIABLE.to_owned(), token.clone());
        Ok((ShellLease { token, environment }, bin_dir))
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
        if let Some(Leased {
            owner: Some(owner), ..
        }) = leases.remove(&token)
        {
            let _removed = fs::remove_file(owner.path);
        }
    }

    /// Revokes a lease once its shell has returned.
    pub fn release(&self, token: &str) {
        let mut leases = self
            .inner
            .leases
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(Leased {
            owner: Some(owner), ..
        }) = leases.remove(token)
        {
            let _removed = fs::remove_file(owner.path);
        }
    }

    /// Answers one request as the listener would, without a socket.
    pub fn invoke(&self, request: &InvokeRequest) -> InvokeReply {
        let Some(runtime) = &self.runtime else {
            return failure(&PluginError::new(
                ErrorCode::ConnectorUnavailable,
                "the plugin service is stopping",
            ));
        };
        runtime.block_on(self.inner.invoke(request))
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
        installed_under(&self.config)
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

fn installed_under(config: &ServiceConfig) -> Result<Vec<InstalledPlugin>, PluginStoreError> {
    match &config.plugins_dir {
        Some(directory) => installed_plugins(directory),
        None => Ok(Vec::new()),
    }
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
        let _woken = UnixStream::connect(&self.inner.socket_path);
        if let Some(handle) = self.listener.take() {
            let _joined = handle.join();
        }
        if let Some(runtime) = self.runtime.take() {
            drop(runtime);
        }
        let _removed = fs::remove_dir_all(&self.inner.root);
    }
}

fn serve(inner: Arc<Inner>, handle: tokio::runtime::Handle, listener: UnixListener) {
    loop {
        let Ok((stream, _address)) = listener.accept() else {
            return;
        };
        if inner.stopping.load(Ordering::SeqCst) {
            return;
        }
        let answering = Arc::clone(&inner);
        let handle = handle.clone();
        let _spawned = thread::Builder::new()
            .name("ansi-plugin-call".to_owned())
            .spawn(move || answer(&answering, &handle, stream));
    }
}

fn answer(inner: &Inner, handle: &tokio::runtime::Handle, stream: UnixStream) {
    let _timeout = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let Ok(reader) = stream.try_clone() else {
        return;
    };
    match read_request(reader) {
        Ok((id, request)) => {
            let reply = handle.block_on(inner.invoke(&request));
            let _written = write_reply(&stream, id, &reply);
        }
        Err(error) => {
            let _written = write_failure(&stream, None, &error.to_string());
        }
    }
}

impl Inner {
    fn installed(&self) -> Result<Vec<InstalledPlugin>, PluginStoreError> {
        installed_under(&self.config)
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
            if let Some(Leased {
                owner: Some(owner), ..
            }) = leases.remove(&token)
            {
                let _removed = fs::remove_file(owner.path);
            }
        }
    }

    /// Lays out, once per grant set, the directory of symlinks a shell with
    /// those grants sees on its PATH.
    fn shim_dir(&self, _grants: &BTreeMap<String, Grants>, web: bool) -> io::Result<PathBuf> {
        let mut names = vec!["call", "ansi-fs"];
        if web {
            names.push(WEB_PROGRAM);
        }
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

    async fn invoke(&self, request: &InvokeRequest) -> InvokeReply {
        let InvokeRequest {
            token,
            plugin,
            argv,
            cwd: _cwd,
        } = request;
        self.sweep_dead_owners();
        let (lease, namespace) = {
            let leases = self
                .leases
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match leases.get(token) {
                Some(leased) => (leased.request.clone(), Arc::clone(&leased.namespace)),
                None => {
                    return failure(&PluginError::new(
                        ErrorCode::PermissionDenied,
                        "this shell holds no plugin lease",
                    ));
                }
            }
        };
        if plugin == "ansi-fs" {
            let argv = argv.clone();
            let session = lease.session_id.clone();
            let response = tokio::task::spawn_blocking(move || -> io::Result<Vec<u8>> {
                if argv.as_slice() == ["list"] {
                    return Ok(namespace.listing(&session)?.into_bytes());
                }
                let mut client = ansi_ninep::Client::connect(
                    namespace.server.socket(),
                    &namespace.binding(&session)?,
                )?;
                match argv.as_slice() {
                    [action, path, offset] if action == "read" => client.read_at(
                        path,
                        offset
                            .parse()
                            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?,
                    ),
                    [action, path, data] if action == "write" => {
                        client.write(path, data.as_bytes())?;
                        Ok(Vec::new())
                    }
                    [action, path, frame] if action == "submit" => {
                        client.submit(path, frame.as_bytes())
                    }
                    arguments => Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("invalid filesystem request ({} arguments)", arguments.len()),
                    )),
                }
            })
            .await;
            let result = response.map_err(io::Error::other).and_then(|result| result);
            return match result {
                Ok(bytes) => InvokeReply {
                    exit_code: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                    data: Some(super::protocol::ReplyData::new(&bytes)),
                },
                Err(error) => InvokeReply {
                    exit_code: 3,
                    stdout: String::new(),
                    stderr: format!("call: {error}\n"),
                    data: None,
                },
            };
        }
        if plugin == WEB_PROGRAM {
            return self.invoke_web(request, &lease).await;
        }
        failure(&PluginError::new(
            ErrorCode::InvalidArguments,
            "plugin commands were replaced by call /tools/SERVER/TOOL JSON",
        ))
    }

    async fn invoke_web(&self, request: &InvokeRequest, lease: &LeaseRequest) -> InvokeReply {
        let Some(config) = &lease.web_search else {
            return failure(&PluginError::new(
                ErrorCode::PermissionDenied,
                "web search is unavailable in this shell",
            ));
        };
        let mut argv = vec![WEB_PROGRAM.to_owned()];
        argv.extend(request.argv.iter().cloned());
        let params = match WebArgs::try_parse_from(argv) {
            Ok(args) => args.params(),
            Err(error) => {
                let exit_code = error.exit_code();
                let (stdout, stderr) = if error.use_stderr() {
                    (String::new(), error.to_string())
                } else {
                    (error.to_string(), String::new())
                };
                return InvokeReply {
                    exit_code,
                    stdout,
                    stderr,
                    data: None,
                };
            }
        };
        let call_id = format!("web_{}", Uuid::new_v4().simple());
        let started_event_id = format!("{WEB_STARTED_EVENT}:{call_id}");
        let mut payload = Map::new();
        payload.insert("call_id".to_owned(), Value::String(call_id.clone()));
        payload.insert(
            "capability".to_owned(),
            Value::String(WEB_CAPABILITY.to_owned()),
        );
        payload.insert("input".to_owned(), Value::Object(params.clone()));
        if let Err(message) = self
            .record(
                lease,
                &started_event_id,
                WEB_STARTED_EVENT,
                payload.clone(),
                lease.event_id.clone(),
            )
            .await
        {
            return failure(&PluginError::new(ErrorCode::ConnectorUnavailable, message));
        }
        let started = Instant::now();
        let abort = WebAbort {
            inner: self,
            token: &request.token,
        };
        let result = match WebSearchClient::new(config.clone()) {
            Ok(client) => client
                .execute(&params, &abort)
                .await
                .map_err(|error| error.to_string()),
            Err(error) => Err(error.to_string()),
        };
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                let mut result = Map::new();
                result.insert("ok".to_owned(), Value::Bool(false));
                result.insert(
                    "error".to_owned(),
                    json!({"code": "web-search-failed", "message": error}),
                );
                result
            }
        };
        let success = result.get("ok").and_then(Value::as_bool) == Some(true);
        payload.insert("ok".to_owned(), Value::Bool(success));
        payload.insert(
            "duration_ms".to_owned(),
            Value::from(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)),
        );
        let event_type = if success {
            WEB_COMPLETED_EVENT
        } else {
            WEB_FAILED_EVENT
        };
        let _recorded = self
            .record(
                lease,
                &format!("{event_type}:{call_id}"),
                event_type,
                payload,
                Some(started_event_id),
            )
            .await;
        let output = format!("{}\n", Value::Object(result));
        if success {
            InvokeReply {
                exit_code: 0,
                stdout: output,
                stderr: String::new(),
                data: None,
            }
        } else {
            InvokeReply {
                exit_code: 1,
                stdout: String::new(),
                stderr: output,
                data: None,
            }
        }
    }

    async fn connection(
        &self,
        credentials: &CredentialStore,
        manifest: &PluginManifest,
        key: &ProviderKey,
        account: &str,
    ) -> Result<Arc<Connection>, PluginError> {
        let connection_key = connection_key(manifest, account);
        let mut connections = self.connections.lock().await;
        if let Some(connection) = connections.get(&connection_key) {
            return Ok(Arc::clone(connection));
        }
        let manager = credentials
            .manager(manifest.auth.provider, key, account, &manifest.server.url)
            .await?;
        let http = reqwest::Client::builder()
            .timeout(HTTP_TIMEOUT)
            .build()
            .map_err(|error| {
                PluginError::new(ErrorCode::ConnectorUnavailable, error.to_string())
            })?;
        let authorized = AuthClient::new(http, manager);
        let client = McpClient::connect_with(authorized, &manifest.server.url, &[]).await?;
        let connection = Arc::new(Connection { client });
        connections.insert(connection_key, Arc::clone(&connection));
        Ok(connection)
    }

    /// Drops a connection whose server refused it, so the next call rebuilds
    /// it with a fresh token.
    async fn forget(&self, manifest: &PluginManifest, account: &str, error: &PluginError) {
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
        connections.remove(&connection_key(manifest, account));
    }

    async fn record(
        &self,
        lease: &LeaseRequest,
        event_id: &str,
        event_type: &str,
        payload: Map<String, Value>,
        caused_by: Option<String>,
    ) -> Result<(), String> {
        let draft = DraftEvent {
            event_type: event_type.to_owned(),
            source: lease.source_label.clone(),
            payload,
            idempotency_key: Some(event_id.to_owned()),
            caused_by,
            session_id: Some(lease.session_id.clone()),
            run_id: None,
            turn_id: None,
        };
        let journal = Arc::clone(&lease.journal);
        let event_id = event_id.to_owned();
        tokio::task::spawn_blocking(move || journal.record(&event_id, &draft))
            .await
            .map_err(|error| error.to_string())?
    }
}

struct WebAbort<'a> {
    inner: &'a Inner,
    token: &'a str,
}

impl AbortSignal for WebAbort<'_> {
    fn reason(&self) -> Option<AbortReason> {
        if self.inner.stopping.load(Ordering::SeqCst) {
            return Some(AbortReason::Cancelled);
        }
        let leases = self
            .inner
            .leases
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if leases.contains_key(self.token) {
            None
        } else {
            Some(AbortReason::Cancelled)
        }
    }
}

fn connection_key(manifest: &PluginManifest, account: &str) -> String {
    format!("{}:{account}", manifest.name)
}

fn failure(error: &PluginError) -> InvokeReply {
    InvokeReply {
        exit_code: error.code.exit_code(),
        stdout: String::new(),
        stderr: format!("{error}\n"),
        data: None,
    }
}
