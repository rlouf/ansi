//! The broker: where a plugin call from inside a shell is checked, made,
//! rendered, and journaled.
//!
//! One broker serves one shell-running context: a run of an agent, or a
//! REPL session's `!` and `!!`. It listens on a Unix socket, hands each
//! shell a lease token in its environment, and answers the shim that
//! connects back with that token. Credentials never enter the shell: the
//! broker attaches them on the far side of the socket, after policy.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use ansi_agent::{
    AbortReason, AbortSignal, CapabilityExecutor, CapabilityInvocation, NativeToolExecutor,
};
use ansi_journal::DraftEvent;
use ansi_plugin::{
    BackendCall, Decision, ErrorCode, Grants, ParsedArgv, Plan, Planned, PluginError,
    PluginManifest, Source, ToolCatalogue, decide, parse_argv, plan, render,
};
use clap::{Parser, Subcommand};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::protocol::{
    InvokeReply, InvokeRequest, ReplyFile, SOCKET_VARIABLE, TOKEN_VARIABLE, read_request,
    write_failure, write_reply,
};
use super::store::InstalledPlugin;

/// The journal fact recorded when a plugin call begins.
pub const CALL_STARTED_EVENT: &str = "ansi.plugin.call.started";
/// The journal fact recorded when a plugin call returns a result.
pub const CALL_COMPLETED_EVENT: &str = "ansi.plugin.call.completed";
/// The journal fact recorded when a plugin call fails.
pub const CALL_FAILED_EVENT: &str = "ansi.plugin.call.failed";
/// Identifies the built-in web command on the existing leased broker connection.
const WEB_PROGRAM: &str = "web";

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

/// A credential the broker attaches to a backend call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccessToken {
    /// The account the credential belongs to, as the journal names it.
    pub account: String,
    /// The bearer secret; never rendered, logged, or journaled.
    pub secret: String,
    /// Extra headers the server needs beside the bearer.
    pub headers: Vec<(String, String)>,
}

/// Supplies credentials for a plugin's connected accounts.
pub trait TokenSource: Send + Sync {
    /// Returns the credential for the named account, or the only one.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorCode::AuthenticationRequired`] when nothing is
    /// connected, [`ErrorCode::AccountAmbiguous`] when several accounts are
    /// connected and none was named, and [`ErrorCode::NotFound`] when the
    /// named account is not connected.
    fn access_token(
        &self,
        manifest: &PluginManifest,
        account: Option<&str>,
    ) -> Result<AccessToken, PluginError>;
}

/// Performs the calls a plan asks for.
pub trait PluginBackend: Send + Sync {
    /// Lists the server's tools for one plugin.
    ///
    /// # Errors
    ///
    /// Returns the server's failure as a plugin error.
    fn catalogue(
        &self,
        manifest: &PluginManifest,
        access: &AccessToken,
    ) -> Result<ToolCatalogue, PluginError>;

    /// Calls one tool.
    ///
    /// # Errors
    ///
    /// Returns the server's failure as a plugin error.
    fn call_tool(
        &self,
        manifest: &PluginManifest,
        access: &AccessToken,
        name: &str,
        input: &Value,
    ) -> Result<Value, PluginError>;

    /// Performs one authenticated GET and returns the JSON body.
    ///
    /// # Errors
    ///
    /// Returns the HTTP failure as a plugin error.
    fn http_get(&self, access: &AccessToken, url: &str) -> Result<Value, PluginError>;
}

/// Records the broker's facts in the journal.
pub trait PluginJournal: Send + Sync {
    /// Records one fact under the given event id.
    ///
    /// # Errors
    ///
    /// Returns a message when the journal refused the fact.
    fn record(&self, event_id: &str, draft: &DraftEvent) -> Result<(), String>;
}

/// A token source with nothing connected.
///
/// Every call ends in `authentication_required`, which is what a plugin
/// reports before anyone has run `ansi plugins connect`.
pub struct NoTokens;

impl TokenSource for NoTokens {
    fn access_token(
        &self,
        manifest: &PluginManifest,
        _account: Option<&str>,
    ) -> Result<AccessToken, PluginError> {
        Err(PluginError::new(
            ErrorCode::AuthenticationRequired,
            format!(
                "{} is not connected; run: ansi plugins connect {}",
                manifest.name, manifest.name
            ),
        ))
    }
}

/// Everything a broker needs to serve one context.
pub struct BrokerConfig {
    /// The session the calls belong to.
    pub session_id: String,
    /// Who the calls come from.
    pub source: Source,
    /// The journal source label, such as `user` or `agent:worker`.
    pub source_label: String,
    /// The permission classes granted per plugin name.
    pub grants: BTreeMap<String, Grants>,
    /// The installed plugins.
    pub plugins: Vec<InstalledPlugin>,
    /// Keeps enabled web-search credentials in the broker instead of the shell.
    pub web_search: Option<ansi_agent::WebSearchConfig>,
    /// The backend that performs calls.
    pub backend: Arc<dyn PluginBackend>,
    /// The credential source.
    pub tokens: Arc<dyn TokenSource>,
    /// The journal.
    pub journal: Arc<dyn PluginJournal>,
    /// The directory the socket and the shim directory are created under.
    pub runtime_dir: PathBuf,
    /// The executable the shim symlinks point at.
    pub shim_executable: PathBuf,
}

/// What a shell receives: a token and the environment that carries it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShellLease {
    /// The token the broker recognizes.
    pub token: String,
    /// The variables to set in the shell's environment.
    pub environment: BTreeMap<String, String>,
}

/// Why a broker could not start.
#[derive(Debug)]
pub struct BrokerError {
    message: String,
}

impl fmt::Display for BrokerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for BrokerError {}

impl From<io::Error> for BrokerError {
    fn from(error: io::Error) -> Self {
        BrokerError {
            message: error.to_string(),
        }
    }
}

struct Lease {
    event_id: Option<String>,
}

struct Inner {
    config: BrokerConfig,
    socket_path: PathBuf,
    bin_dir: PathBuf,
    leases: Mutex<BTreeMap<String, Lease>>,
    catalogues: Mutex<BTreeMap<String, ToolCatalogue>>,
    stopping: AtomicBool,
}

/// One running broker.
///
/// Dropping it stops the listener and removes its socket and shim
/// directory.
pub struct PluginBroker {
    inner: Arc<Inner>,
    listener: Option<thread::JoinHandle<()>>,
}

impl PluginBroker {
    /// Binds the socket, lays out the shim directory, and starts listening.
    ///
    /// Symlinks to the `ansi` executable expose granted plugins and enabled
    /// web access as commands on the shell's PATH.
    ///
    /// # Errors
    ///
    /// Returns [`BrokerError`] when a granted plugin conflicts with built-in
    /// web access, or the directories or socket cannot be created.
    pub fn start(config: BrokerConfig) -> Result<Self, BrokerError> {
        if config.web_search.is_some() && config.grants.contains_key(WEB_PROGRAM) {
            for plugin in &config.plugins {
                if plugin.manifest.name.as_str() == WEB_PROGRAM {
                    return Err(BrokerError {
                        message: "plugin web conflicts with built-in web access".to_owned(),
                    });
                }
            }
        }
        let key = Uuid::new_v4().simple().to_string();
        let root = config
            .runtime_dir
            .join(format!("ansi-plugins-{}", &key[..12]));
        fs::create_dir_all(&root)?;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
        let bin_dir = root.join("bin");
        fs::create_dir_all(&bin_dir)?;
        for plugin in &config.plugins {
            let name = plugin.manifest.name.as_str();
            if !config.grants.contains_key(name) {
                continue;
            }
            std::os::unix::fs::symlink(&config.shim_executable, bin_dir.join(name))?;
        }
        if config.web_search.is_some() {
            std::os::unix::fs::symlink(&config.shim_executable, bin_dir.join(WEB_PROGRAM))?;
        }
        let socket_path = root.join("broker.sock");
        let listener = UnixListener::bind(&socket_path)?;
        let inner = Arc::new(Inner {
            config,
            socket_path,
            bin_dir,
            leases: Mutex::new(BTreeMap::new()),
            catalogues: Mutex::new(BTreeMap::new()),
            stopping: AtomicBool::new(false),
        });
        let serving = Arc::clone(&inner);
        let handle = thread::Builder::new()
            .name("ansi-plugin-broker".to_owned())
            .spawn(move || serve(serving, listener))?;
        Ok(PluginBroker {
            inner,
            listener: Some(handle),
        })
    }

    /// Returns the socket the shim connects to.
    pub fn socket_path(&self) -> &Path {
        &self.inner.socket_path
    }

    /// Issues a lease for one shell.
    ///
    /// `event_id` is the journal event the shell runs under; the plugin
    /// calls made from that shell are journaled as caused by it.
    pub fn lease(&self, event_id: Option<String>) -> ShellLease {
        let token = Uuid::new_v4().simple().to_string();
        let mut leases = self
            .inner
            .leases
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        leases.insert(token.clone(), Lease { event_id });
        let mut environment = BTreeMap::new();
        let path = match std::env::var("PATH") {
            Ok(existing) if !existing.is_empty() => {
                format!("{}:{existing}", self.inner.bin_dir.display())
            }
            Ok(_) | Err(_) => self.inner.bin_dir.display().to_string(),
        };
        environment.insert("PATH".to_owned(), path);
        environment.insert(
            SOCKET_VARIABLE.to_owned(),
            self.inner.socket_path.display().to_string(),
        );
        environment.insert(TOKEN_VARIABLE.to_owned(), token.clone());
        ShellLease { token, environment }
    }

    /// Revokes a lease once its shell has returned.
    pub fn release(&self, token: &str) {
        let mut leases = self
            .inner
            .leases
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        leases.remove(token);
    }

    /// Answers one request as the listener would, without a socket.
    ///
    /// Tests and the REPL's own commands use this directly.
    pub fn invoke(&self, request: &InvokeRequest) -> InvokeReply {
        self.inner.invoke(request)
    }
}

impl Drop for PluginBroker {
    fn drop(&mut self) {
        self.inner.stopping.store(true, Ordering::SeqCst);
        let _woken = UnixStream::connect(&self.inner.socket_path);
        if let Some(handle) = self.listener.take() {
            let _joined = handle.join();
        }
        let _removed = fs::remove_file(&self.inner.socket_path);
        let _removed = fs::remove_dir_all(&self.inner.bin_dir);
        if let Some(root) = self.inner.socket_path.parent() {
            let _removed = fs::remove_dir(root);
        }
    }
}

fn serve(inner: Arc<Inner>, listener: UnixListener) {
    loop {
        let Ok((stream, _address)) = listener.accept() else {
            return;
        };
        if inner.stopping.load(Ordering::SeqCst) {
            return;
        }
        let handler = Arc::clone(&inner);
        let _spawned = thread::Builder::new()
            .name("ansi-plugin-call".to_owned())
            .spawn(move || answer(&handler, stream));
    }
}

fn answer(inner: &Inner, stream: UnixStream) {
    let _timeout = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let Ok(reader) = stream.try_clone() else {
        return;
    };
    match read_request(reader) {
        Ok((id, request)) => {
            let reply = inner.invoke(&request);
            let _written = write_reply(&stream, id, &reply);
        }
        Err(error) => {
            let _written = write_failure(&stream, None, &error.to_string());
        }
    }
}

impl Inner {
    fn invoke(&self, request: &InvokeRequest) -> InvokeReply {
        let InvokeRequest {
            token,
            plugin,
            argv,
            cwd: _cwd,
        } = request;
        let event_id = {
            let leases = self
                .leases
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match leases.get(token) {
                Some(lease) => lease.event_id.clone(),
                None => {
                    return failure(&PluginError::new(
                        ErrorCode::PermissionDenied,
                        "this shell holds no plugin lease",
                    ));
                }
            }
        };
        if plugin == WEB_PROGRAM && self.config.web_search.is_some() {
            return match self.invoke_web(request, event_id.as_deref()) {
                Ok(reply) => reply,
                Err(error) => failure(&error),
            };
        }
        let mut installed = None;
        for candidate in &self.config.plugins {
            if candidate.manifest.name.as_str() == plugin {
                installed = Some(candidate);
                break;
            }
        }
        let Some(installed) = installed else {
            return failure(&PluginError::new(
                ErrorCode::InvalidArguments,
                format!("{plugin} is not an installed plugin"),
            ));
        };
        let manifest = &installed.manifest;
        let grants = self.config.grants.get(plugin).cloned().unwrap_or_default();
        let parsed = match parse_argv(manifest, argv) {
            Ok(ParsedArgv::Help(text)) => {
                return InvokeReply {
                    exit_code: 0,
                    stdout: text,
                    stderr: String::new(),
                    file: None,
                };
            }
            Ok(ParsedArgv::Command(parsed)) => parsed,
            Err(error) => return failure(&error),
        };
        let access = match self
            .config
            .tokens
            .access_token(manifest, parsed.account.as_deref())
        {
            Ok(access) => access,
            Err(error) => return failure(&error),
        };
        let catalogue = match self.catalogue(manifest, &access) {
            Ok(catalogue) => catalogue,
            Err(error) => return failure(&error),
        };
        let plan = match plan(manifest, &catalogue, argv) {
            Ok(Planned::Call(plan)) => plan,
            Ok(Planned::Help(text)) => {
                return InvokeReply {
                    exit_code: 0,
                    stdout: text,
                    stderr: String::new(),
                    file: None,
                };
            }
            Err(error) => return failure(&error),
        };
        match decide(plan.permission, &grants, self.config.source) {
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
        let mut payload = call_payload(manifest, &access, &plan);
        payload.insert("call_id".to_owned(), Value::String(call_id.clone()));
        let started_event_id = format!("{CALL_STARTED_EVENT}:{call_id}");
        if let Err(message) = self.record(
            &started_event_id,
            CALL_STARTED_EVENT,
            payload.clone(),
            event_id.as_deref(),
        ) {
            return failure(&PluginError::new(ErrorCode::ConnectorUnavailable, message));
        }
        let outcome = self.perform(manifest, &access, &plan);
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        payload.insert("duration_ms".to_owned(), Value::from(duration_ms));
        match outcome {
            Ok(result) => match render(&plan, &result) {
                Ok(rendered) => {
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
                    let _recorded = self.record(
                        &format!("{CALL_COMPLETED_EVENT}:{call_id}"),
                        CALL_COMPLETED_EVENT,
                        payload,
                        Some(&started_event_id),
                    );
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
                Err(error) => {
                    self.record_failure(&call_id, &started_event_id, payload, &error);
                    failure(&error)
                }
            },
            Err(error) => {
                self.record_failure(&call_id, &started_event_id, payload, &error);
                failure(&error)
            }
        }
    }

    fn invoke_web(
        &self,
        request: &InvokeRequest,
        event_id: Option<&str>,
    ) -> Result<InvokeReply, PluginError> {
        let Some(config) = &self.config.web_search else {
            return Err(PluginError::new(
                ErrorCode::PermissionDenied,
                "web search is unavailable in this shell",
            ));
        };
        let mut argv = vec![WEB_PROGRAM.to_owned()];
        argv.extend(request.argv.clone());
        let params = match WebArgs::try_parse_from(argv) {
            Ok(args) => args.params(),
            Err(error) => {
                let exit_code = error.exit_code();
                let (stdout, stderr) = if error.use_stderr() {
                    (String::new(), error.to_string())
                } else {
                    (error.to_string(), String::new())
                };
                return Ok(InvokeReply {
                    exit_code,
                    stdout,
                    stderr,
                    file: None,
                });
            }
        };
        let call_id = format!("web_{}", Uuid::new_v4().simple());
        let started_event_id = format!("ansi.web.call.started:{call_id}");
        let mut payload = Map::new();
        payload.insert("call_id".to_owned(), Value::String(call_id.clone()));
        payload.insert(
            "capability".to_owned(),
            Value::String("zeta.web_search".to_owned()),
        );
        payload.insert("input".to_owned(), Value::Object(params.clone()));
        self.record(
            &started_event_id,
            "ansi.web.call.started",
            payload.clone(),
            event_id,
        )
        .map_err(|error| PluginError::new(ErrorCode::ConnectorUnavailable, error))?;
        let invocation = CapabilityInvocation {
            capability_id: "zeta.web_search"
                .parse()
                .expect("valid built-in capability"),
            params,
            base_directory: Some(request.cwd.clone()),
            effect_key: None,
            event_id: Some(started_event_id.clone()),
        };
        let started = Instant::now();
        let result = (|| {
            let mut executor = NativeToolExecutor::default()
                .with_web_search(config.clone())
                .map_err(|error| error.to_string())?;
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| error.to_string())?;
            runtime
                .block_on(executor.execute(
                    &invocation,
                    &WebAbort {
                        inner: self,
                        token: &request.token,
                    },
                ))
                .map_err(|error| error.to_string())
        })();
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
            "ansi.web.call.completed"
        } else {
            "ansi.web.call.failed"
        };
        self.record(
            &format!("{event_type}:{call_id}"),
            event_type,
            payload,
            Some(&started_event_id),
        )
        .map_err(|error| PluginError::new(ErrorCode::ConnectorUnavailable, error))?;
        let output = format!("{}\n", Value::Object(result));
        Ok(if success {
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
        })
    }

    fn catalogue(
        &self,
        manifest: &PluginManifest,
        access: &AccessToken,
    ) -> Result<ToolCatalogue, PluginError> {
        let key = format!("{}:{}", manifest.name, access.account);
        {
            let catalogues = self
                .catalogues
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(catalogue) = catalogues.get(&key) {
                return Ok(catalogue.clone());
            }
        }
        let catalogue = self.config.backend.catalogue(manifest, access)?;
        catalogue.covers(manifest)?;
        let mut catalogues = self
            .catalogues
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        catalogues.insert(key, catalogue.clone());
        Ok(catalogue)
    }

    fn perform(
        &self,
        manifest: &PluginManifest,
        access: &AccessToken,
        plan: &Plan,
    ) -> Result<Value, PluginError> {
        match &plan.call {
            BackendCall::Tool { name, input } => {
                self.config.backend.call_tool(manifest, access, name, input)
            }
            BackendCall::Http {
                method: _method,
                url,
            } => self.config.backend.http_get(access, url),
        }
    }

    fn record(
        &self,
        event_id: &str,
        event_type: &str,
        payload: Map<String, Value>,
        caused_by: Option<&str>,
    ) -> Result<(), String> {
        let draft = DraftEvent {
            event_type: event_type.to_owned(),
            source: self.config.source_label.clone(),
            payload,
            idempotency_key: Some(event_id.to_owned()),
            caused_by: caused_by.map(str::to_owned),
            session_id: Some(self.config.session_id.clone()),
            run_id: None,
            turn_id: None,
        };
        self.config.journal.record(event_id, &draft)
    }

    fn record_failure(
        &self,
        call_id: &str,
        started_event_id: &str,
        mut payload: Map<String, Value>,
        error: &PluginError,
    ) {
        payload.insert(
            "error".to_owned(),
            json!({"code": error.code.name(), "message": error.message}),
        );
        let _recorded = self.record(
            &format!("{CALL_FAILED_EVENT}:{call_id}"),
            CALL_FAILED_EVENT,
            payload,
            Some(started_event_id),
        );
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

fn call_payload(
    manifest: &PluginManifest,
    access: &AccessToken,
    plan: &Plan,
) -> Map<String, Value> {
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
    payload.insert("account".to_owned(), Value::String(access.account.clone()));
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

fn failure(error: &PluginError) -> InvokeReply {
    InvokeReply {
        exit_code: error.code.exit_code(),
        stdout: String::new(),
        stderr: format!("{error}\n"),
        file: None,
    }
}
