//! The plugin service: one per host process, serving every shell that runs
//! in it.
//!
//! It listens on a Unix socket, hands each shell a lease token in its
//! environment, and answers the shim that connects back with that token.
//! It keeps one connection per plugin and account across turns, caches
//! each server's tool catalogue, and asks rmcp's authorization manager for
//! tokens, so credentials never enter a shell and no turn pays a handshake
//! the previous one already paid.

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
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ansi_agent::{AbortReason, AbortSignal, WebSearchClient};
use ansi_journal::DraftEvent;
use ansi_plugin::{
    BackendCall, Decision, ErrorCode, Grants, ParsedArgv, Plan, Planned, PluginError,
    PluginManifest, Source, ToolCatalogue, decide, parse_argv, plan, render,
};
use clap::{Parser, Subcommand};
use rmcp::transport::auth::{AuthClient, AuthorizationManager};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::credentials::{CredentialStore, ProviderKey};
use super::protocol::{
    InvokeReply, InvokeRequest, ReplyFile, SOCKET_VARIABLE, TOKEN_VARIABLE, read_request,
    write_failure, write_reply,
};
use super::store::{InstalledPlugin, PluginStoreError, installed_plugins};
use crate::host::mcp::{McpClient, status_error};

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
const CATALOGUE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const HTTP_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;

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
    /// Where tool catalogues are cached between processes.
    pub cache_dir: Option<PathBuf>,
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
            cache_dir: home
                .as_ref()
                .map(|home| home.join(".ansi").join("cache").join("catalogues")),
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
    manager: Arc<tokio::sync::Mutex<AuthorizationManager>>,
}

#[derive(Serialize, Deserialize)]
struct CachedCatalogue {
    fetched_at: u64,
    catalogue: ToolCatalogue,
}

struct Inner {
    config: ServiceConfig,
    root: PathBuf,
    socket_path: PathBuf,
    leases: Mutex<BTreeMap<String, Leased>>,
    shim_dirs: Mutex<BTreeMap<String, PathBuf>>,
    connections: tokio::sync::Mutex<BTreeMap<String, Arc<Connection>>>,
    catalogues: Mutex<BTreeMap<String, CachedCatalogue>>,
    stopping: AtomicBool,
}

/// The plugin service of one host process.
///
/// Dropping it stops the listener and removes its socket and shim
/// directories.
pub struct PluginService {
    inner: Arc<Inner>,
    runtime: Option<tokio::runtime::Runtime>,
    listener: Option<thread::JoinHandle<()>>,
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
            connections: tokio::sync::Mutex::new(BTreeMap::new()),
            catalogues: Mutex::new(BTreeMap::new()),
            stopping: AtomicBool::new(false),
        });
        let serving = Arc::clone(&inner);
        let handle = runtime.handle().clone();
        let thread = thread::Builder::new()
            .name("ansi-plugin-listener".to_owned())
            .spawn(move || serve(serving, handle, listener))?;
        Ok(Arc::new(PluginService {
            inner,
            runtime: Some(runtime),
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

    /// Issues a lease for one shell.
    ///
    /// The shell's PATH gains a directory holding one symlink per granted
    /// plugin, and one for `web` when the lease carries web access, so it
    /// finds `gmail` and nothing else.
    ///
    /// # Errors
    ///
    /// Returns the error when a granted plugin is named `web` while web
    /// access is on, or when the shim directory cannot be laid out.
    pub fn lease(&self, request: LeaseRequest) -> io::Result<ShellLease> {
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
    pub fn lease_owned(&self, request: LeaseRequest, pid: u32) -> io::Result<OwnedLease> {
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
        &self,
        request: LeaseRequest,
        owner: Option<Owner>,
    ) -> io::Result<(ShellLease, PathBuf)> {
        if request.web_search.is_some() && request.grants.contains_key(WEB_PROGRAM) {
            return Err(io::Error::other(
                "plugin web conflicts with built-in web access",
            ));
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
        leases.insert(token.clone(), Leased { request, owner });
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
            runtime.shutdown_background();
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
    fn shim_dir(&self, grants: &BTreeMap<String, Grants>, web: bool) -> io::Result<PathBuf> {
        let mut names = Vec::with_capacity(grants.len() + 1);
        for name in grants.keys() {
            names.push(name.as_str());
        }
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
        let lease = {
            let leases = self
                .leases
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match leases.get(token) {
                Some(leased) => leased.request.clone(),
                None => {
                    return failure(&PluginError::new(
                        ErrorCode::PermissionDenied,
                        "this shell holds no plugin lease",
                    ));
                }
            }
        };
        if plugin == WEB_PROGRAM && lease.web_search.is_some() {
            return self.invoke_web(request, &lease).await;
        }
        let installed = match self.installed() {
            Ok(installed) => installed,
            Err(error) => {
                return failure(&PluginError::new(
                    ErrorCode::ConnectorUnavailable,
                    format!("plugin store: {error}"),
                ));
            }
        };
        let mut found = None;
        for candidate in installed {
            if candidate.manifest.name.as_str() == plugin {
                found = Some(candidate);
                break;
            }
        }
        let Some(installed) = found else {
            return failure(&PluginError::new(
                ErrorCode::InvalidArguments,
                format!("{plugin} is not an installed plugin"),
            ));
        };
        let manifest = &installed.manifest;
        let grants = lease.grants.get(plugin).cloned().unwrap_or_default();
        let parsed = match parse_argv(manifest, argv) {
            Ok(ParsedArgv::Help(text)) => return help(text),
            Ok(ParsedArgv::Command(parsed)) => parsed,
            Err(error) => return failure(&error),
        };
        let Some(credentials) = &self.config.credentials else {
            return failure(&PluginError::new(
                ErrorCode::AuthenticationRequired,
                "no credential store; HOME is not set",
            ));
        };
        let key = ProviderKey::of(manifest.auth.provider, &manifest.server.url);
        let account = match credentials.resolve_account(manifest, &key, parsed.account.as_deref()) {
            Ok(account) => account,
            Err(error) => return failure(&error),
        };
        let connection = match self.connection(credentials, manifest, &key, &account).await {
            Ok(connection) => connection,
            Err(error) => return failure(&error),
        };
        let catalogue = match self.catalogue(&connection, manifest, &account).await {
            Ok(catalogue) => catalogue,
            Err(error) => {
                self.forget(manifest, &account, &error).await;
                return failure(&error);
            }
        };
        let plan = match plan(manifest, &catalogue, argv) {
            Ok(Planned::Call(plan)) => plan,
            Ok(Planned::Help(text)) => return help(text),
            Err(error) => return failure(&error),
        };
        match decide(plan.permission, &grants, lease.source) {
            Decision::Allowed => {}
            Decision::Denied => {
                return failure(&PluginError::new(
                    ErrorCode::PermissionDenied,
                    format!(
                        "{plugin} {} is a {} command this agent may not run",
                        plan.command,
                        plan.permission.name()
                    ),
                ));
            }
            Decision::ApprovalRequired => {
                let mut line = format!("!!{plugin}");
                for argument in argv {
                    line.push(' ');
                    line.push_str(&shell_words::quote(argument));
                }
                return failure(&PluginError::new(
                    ErrorCode::ApprovalRequired,
                    format!(
                        "{plugin} {} needs a person to run it; from the REPL: {line}",
                        plan.command
                    ),
                ));
            }
        }

        let call_id = format!("plugin_{}", Uuid::new_v4().simple());
        let started = Instant::now();
        let mut payload = call_payload(manifest, &account, &plan);
        payload.insert("call_id".to_owned(), Value::String(call_id.clone()));
        let started_event_id = format!("{CALL_STARTED_EVENT}:{call_id}");
        if let Err(message) = self
            .record(
                &lease,
                &started_event_id,
                CALL_STARTED_EVENT,
                payload.clone(),
                lease.event_id.clone(),
            )
            .await
        {
            return failure(&PluginError::new(ErrorCode::ConnectorUnavailable, message));
        }
        let outcome = self.perform(&connection, &plan).await;
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        payload.insert("duration_ms".to_owned(), Value::from(duration_ms));
        let rendered = match outcome.and_then(|result| render(&plan, &result)) {
            Ok(rendered) => rendered,
            Err(error) => {
                self.forget(manifest, &account, &error).await;
                payload.insert(
                    "error".to_owned(),
                    json!({"code": error.code.name(), "message": error.message}),
                );
                let _recorded = self
                    .record(
                        &lease,
                        &format!("{CALL_FAILED_EVENT}:{call_id}"),
                        CALL_FAILED_EVENT,
                        payload,
                        Some(started_event_id),
                    )
                    .await;
                return failure(&error);
            }
        };
        let mut meta = Map::new();
        meta.insert(
            "stdout_chars".to_owned(),
            Value::from(rendered.stdout.chars().count()),
        );
        if let Some(file) = &rendered.file {
            meta.insert("file_bytes".to_owned(), Value::from(file.bytes.len()));
            meta.insert(
                "file_path".to_owned(),
                Value::String(file.path.display().to_string()),
            );
        }
        payload.insert("result".to_owned(), Value::Object(meta));
        let _recorded = self
            .record(
                &lease,
                &format!("{CALL_COMPLETED_EVENT}:{call_id}"),
                CALL_COMPLETED_EVENT,
                payload,
                Some(started_event_id),
            )
            .await;
        let file = rendered
            .file
            .map(|file| ReplyFile::new(file.path.display().to_string(), &file.bytes));
        InvokeReply {
            exit_code: 0,
            stdout: rendered.stdout,
            stderr: String::new(),
            file,
        }
    }

    /// Runs the `web` program: the run's web-search capability, reached
    /// through the shell like a plugin so its credentials stay here.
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
                    file: None,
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
                file: None,
            }
        } else {
            InvokeReply {
                exit_code: 1,
                stdout: String::new(),
                stderr: output,
                file: None,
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
        let manager = Arc::clone(&authorized.auth_manager);
        let client = McpClient::connect_with(authorized, &manifest.server.url, &[]).await?;
        let connection = Arc::new(Connection { client, manager });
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

    async fn catalogue(
        &self,
        connection: &Connection,
        manifest: &PluginManifest,
        account: &str,
    ) -> Result<ToolCatalogue, PluginError> {
        let key = catalogue_key(manifest, account);
        if let Some(catalogue) = self.cached_catalogue(&key, manifest) {
            return Ok(catalogue);
        }
        let catalogue = connection.client.list_tools().await?;
        catalogue.covers(manifest)?;
        let cached = CachedCatalogue {
            fetched_at: unix_now(),
            catalogue: catalogue.clone(),
        };
        if let Some(cache_dir) = &self.config.cache_dir
            && let Ok(text) = serde_json::to_string(&cached)
            && fs::create_dir_all(cache_dir).is_ok()
        {
            let _written = fs::write(cache_dir.join(format!("{key}.json")), text);
        }
        self.catalogues
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(key, cached);
        Ok(catalogue)
    }

    fn cached_catalogue(&self, key: &str, manifest: &PluginManifest) -> Option<ToolCatalogue> {
        let fresh = |cached: &CachedCatalogue| {
            unix_now().saturating_sub(cached.fetched_at) < CATALOGUE_TTL.as_secs()
                && cached.catalogue.covers(manifest).is_ok()
        };
        {
            let catalogues = self
                .catalogues
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(cached) = catalogues.get(key)
                && fresh(cached)
            {
                return Some(cached.catalogue.clone());
            }
        }
        let cache_dir = self.config.cache_dir.as_ref()?;
        let bytes = fs::read(cache_dir.join(format!("{key}.json"))).ok()?;
        let cached: CachedCatalogue = serde_json::from_slice(&bytes).ok()?;
        if !fresh(&cached) {
            return None;
        }
        let catalogue = cached.catalogue.clone();
        self.catalogues
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(key.to_owned(), cached);
        Some(catalogue)
    }

    async fn perform(&self, connection: &Connection, plan: &Plan) -> Result<Value, PluginError> {
        match &plan.call {
            BackendCall::Tool { name, input } => {
                Ok(connection.client.call_tool(name, input).await?)
            }
            BackendCall::Http {
                method: _method,
                url,
            } => {
                let bearer = connection
                    .manager
                    .lock()
                    .await
                    .get_access_token()
                    .await
                    .map_err(|error| {
                        PluginError::new(ErrorCode::AuthenticationRequired, error.to_string())
                    })?;
                http_get(url, &bearer).await
            }
        }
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

async fn http_get(url: &str, bearer: &str) -> Result<Value, PluginError> {
    let client = reqwest::Client::builder()
        .timeout(HTTP_TIMEOUT)
        .build()
        .map_err(|error| PluginError::new(ErrorCode::ConnectorUnavailable, error.to_string()))?;
    let response = client
        .get(url)
        .bearer_auth(bearer)
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|error| {
            PluginError::new(
                ErrorCode::ConnectorUnavailable,
                format!("the request failed: {error}"),
            )
        })?;
    let status = response.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(status_error(status).into());
    }
    let bytes = response.bytes().await.map_err(|error| {
        PluginError::new(
            ErrorCode::ConnectorUnavailable,
            format!("the response could not be read: {error}"),
        )
    })?;
    if bytes.len() > MAX_BODY_BYTES {
        return Err(PluginError::new(
            ErrorCode::OutputTruncated,
            "the response is larger than the service accepts",
        ));
    }
    serde_json::from_slice(&bytes).map_err(|error| {
        PluginError::new(
            ErrorCode::ConnectorUnavailable,
            format!("the response is not JSON: {error}"),
        )
    })
}

/// Cancels a web call the moment its shell's lease is released or the
/// service stops.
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

fn catalogue_key(manifest: &PluginManifest, account: &str) -> String {
    let material = format!(
        "{}\n{}\n{account}",
        manifest.content_address, manifest.server.url
    );
    blake3::hash(material.as_bytes()).to_hex()[..32].to_owned()
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn call_payload(manifest: &PluginManifest, account: &str, plan: &Plan) -> Map<String, Value> {
    let mut payload = Map::new();
    payload.insert(
        "plugin".to_owned(),
        Value::String(manifest.name.as_str().to_owned()),
    );
    payload.insert("version".to_owned(), Value::from(manifest.version));
    payload.insert(
        "manifest".to_owned(),
        Value::String(manifest.content_address.to_string()),
    );
    payload.insert("account".to_owned(), Value::String(account.to_owned()));
    payload.insert("command".to_owned(), Value::String(plan.command.clone()));
    payload.insert(
        "permission".to_owned(),
        Value::String(plan.permission.name().to_owned()),
    );
    match &plan.call {
        BackendCall::Tool { name, input } => {
            payload.insert("tool".to_owned(), Value::String(name.clone()));
            payload.insert("input".to_owned(), input.clone());
        }
        BackendCall::Http { method, url } => {
            payload.insert("method".to_owned(), Value::String(method.clone()));
            payload.insert("url".to_owned(), Value::String(url.clone()));
        }
    }
    payload
}

fn help(text: String) -> InvokeReply {
    InvokeReply {
        exit_code: 0,
        stdout: text,
        stderr: String::new(),
        file: None,
    }
}

fn failure(error: &PluginError) -> InvokeReply {
    InvokeReply {
        exit_code: error.code.exit_code(),
        stdout: String::new(),
        stderr: format!("{error}\n"),
        file: None,
    }
}
