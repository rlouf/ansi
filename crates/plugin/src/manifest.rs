//! The plugin manifest: identity, MCP server, authentication, tool policies,
//! declarative webhooks, and supervised event listeners.

use std::collections::BTreeMap;
use std::fmt;

use ansi_substrate::{Hash, hash_bytes};
use serde::{Deserialize, Serialize};

mod documents;

use documents::{
    AuthDocument, AuthEntryDocument, HookCommand, HooksDocument, ListenerDocument,
    ManifestDocument, McpDocument, StdioMcpDocument, WebhookDocument, WebhookVerifyDocument,
};

use crate::Permission;

/// The manifest format this crate reads.
pub const MANIFEST_VERSION: u32 = 1;

/// Why a manifest document is not a valid plugin declaration.
///
/// # Examples
///
/// ```
/// let error = ansi_plugin::parse_manifest(b"name: [").unwrap_err();
/// assert_eq!(error.field(), None);
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManifestError {
    field: Option<String>,
    message: String,
}

impl ManifestError {
    fn new(field: Option<&str>, message: impl Into<String>) -> Self {
        ManifestError {
            field: field.map(str::to_owned),
            message: message.into(),
        }
    }

    /// Returns the dotted path of the offending field, when one is known.
    pub fn field(&self) -> Option<&str> {
        self.field.as_deref()
    }

    /// Returns the message.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for ManifestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.field {
            Some(field) => write!(formatter, "{field}: {}", self.message),
            None => formatter.write_str(&self.message),
        }
    }
}

impl std::error::Error for ManifestError {}

/// A validated plugin name: lowercase letters, digits, and hyphens.
///
/// The name is the program the model runs and the directory the plugin is
/// installed under, so it is validated once here.
///
/// # Examples
///
/// ```
/// use ansi_plugin::PluginName;
///
/// assert!(PluginName::new("gmail").is_ok());
/// assert!(PluginName::new("Gmail").is_err());
/// assert!(PluginName::new("ansi").is_err());
/// ```
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct PluginName(String);

impl PluginName {
    /// Validates a name.
    ///
    /// # Errors
    ///
    /// Returns [`ManifestError`] when the name is empty, has characters other
    /// than lowercase letters, digits, and hyphens, starts or ends with a
    /// hyphen, or is `ansi`, which is the multicall binary's own name.
    pub fn new(name: impl Into<String>) -> Result<Self, ManifestError> {
        let name = name.into();
        if name.is_empty() {
            return Err(ManifestError::new(Some("name"), "must not be empty"));
        }
        if name == "ansi" {
            return Err(ManifestError::new(Some("name"), "ansi is reserved"));
        }
        if name.starts_with('-') || name.ends_with('-') {
            return Err(ManifestError::new(
                Some("name"),
                "must not start or end with a hyphen",
            ));
        }
        for character in name.chars() {
            let allowed =
                character.is_ascii_lowercase() || character.is_ascii_digit() || character == '-';
            if !allowed {
                return Err(ManifestError::new(
                    Some("name"),
                    "must use lowercase letters, digits, and hyphens",
                ));
            }
        }
        Ok(PluginName(name))
    }

    /// Returns the name as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for PluginName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Working directory policy for a host-side stdio MCP server.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StdioCwd {
    /// Run in the active workspace directory (falling back to the plugin directory).
    #[default]
    Workspace,
    /// Run in the plugin's own directory.
    Plugin,
}

/// Host-side child process speaking MCP over newline-delimited JSON-RPC on stdin/stdout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StdioMcpSpec {
    /// Executable and arguments to spawn on the host.
    pub command: Vec<String>,
    /// Host environment variable names forwarded to the child process.
    pub env: Vec<String>,
    /// Working directory policy for the spawned process.
    pub cwd: StdioCwd,
}

/// How the host connects to a plugin's MCP server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum McpSpec {
    /// Streamable HTTP MCP server at an HTTPS (or loopback HTTP) URL.
    Http(String),
    /// Host-side child process speaking MCP over stdio.
    Stdio(StdioMcpSpec),
}

impl McpSpec {
    /// Returns the Streamable HTTP URL when this is an HTTP MCP server.
    #[must_use]
    pub fn http_url(&self) -> Option<&str> {
        match self {
            Self::Http(url) => Some(url.as_str()),
            Self::Stdio(_) => None,
        }
    }

    /// Returns the stdio process specification when this is a stdio MCP server.
    #[must_use]
    pub fn stdio(&self) -> Option<&StdioMcpSpec> {
        match self {
            Self::Http(_) => None,
            Self::Stdio(spec) => Some(spec),
        }
    }
}

/// Pre-registered OAuth client identifiers for servers without Dynamic Client Registration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OAuthClientSpec {
    /// Literal client ID (OAuth client IDs for installed/public clients are not secrets).
    pub client_id: Option<String>,
    /// Host environment variable holding the OAuth client ID.
    pub client_id_env: Option<String>,
    /// Host environment variable holding the optional OAuth client secret.
    pub client_secret_env: Option<String>,
}

/// How the host authenticates the user to an MCP server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthSpec {
    /// No authentication (local dev HTTP servers, public endpoints, or stdio MCPs).
    None,
    /// Static bearer token (`Authorization: Bearer <secret>`), stored in the
    /// host credential store or read from an optional host environment variable.
    Bearer {
        /// Optional host environment variable holding the bearer token.
        env: Option<String>,
    },
    /// Static API key sent in a named HTTP header (`<header>: <prefix><secret>`).
    Header {
        /// Lowercase HTTP header name (for example `x-api-key`).
        header: String,
        /// Optional literal prefix prepended to the secret.
        prefix: Option<String>,
        /// Optional host environment variable holding the secret.
        env: Option<String>,
    },
    /// OAuth 2.0 authorization code with PKCE, run by the host.
    OAuth2 {
        /// The identity provider, which fixes endpoints and registration.
        provider: OAuthProvider,
        /// The OAuth scopes to request (empty defaults to server-discovered MCP scopes).
        scopes: Vec<String>,
        /// A tool whose result names the connected account, when the provider
        /// offers no identity endpoint of its own.
        identity: Option<IdentitySpec>,
        /// Optional pre-registered OAuth client identifiers for `provider: mcp`.
        client: Option<OAuthClientSpec>,
    },
}

impl AuthSpec {
    /// Returns the coarse [`AuthKind`] discriminant for serialization and reporting.
    #[must_use]
    pub const fn kind(&self) -> AuthKind {
        match self {
            Self::None => AuthKind::None,
            Self::Bearer { .. } => AuthKind::Bearer,
            Self::Header { .. } => AuthKind::Header,
            Self::OAuth2 { .. } => AuthKind::Oauth2,
        }
    }

    /// Returns the optional secret environment variable name for bearer/header auth.
    #[must_use]
    pub fn env(&self) -> Option<&str> {
        match self {
            Self::Bearer { env } | Self::Header { env, .. } => env.as_deref(),
            Self::None | Self::OAuth2 { .. } => None,
        }
    }

    /// Returns the static header name when using [`AuthSpec::Header`].
    #[must_use]
    pub fn header(&self) -> Option<&str> {
        match self {
            Self::Header { header, .. } => Some(header.as_str()),
            Self::None | Self::Bearer { .. } | Self::OAuth2 { .. } => None,
        }
    }

    /// Returns the OAuth scopes slice (empty for non-OAuth variants).
    #[must_use]
    pub fn scopes(&self) -> &[String] {
        match self {
            Self::OAuth2 { scopes, .. } => scopes.as_slice(),
            Self::None | Self::Bearer { .. } | Self::Header { .. } => &[],
        }
    }
}

/// A tool call that names the account behind a connection.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdentitySpec {
    /// The tool to call with no arguments.
    pub tool: String,
    /// The field of its result holding the account name.
    pub field: String,
}

/// The identity providers the host knows how to authorize against.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OAuthProvider {
    /// Google accounts, through Google's OAuth 2.0 endpoints.
    Google,
    /// The server's own authorization, discovered from its metadata as the
    /// MCP specification describes, registering the client dynamically.
    #[default]
    Mcp,
}

/// The authentication kinds a plugin may declare.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthKind {
    #[default]
    /// OAuth 2.0 authorization code with PKCE, run by the host.
    Oauth2,
    /// No authentication (local dev HTTP servers, public endpoints, or stdio MCPs).
    None,
    /// Static bearer token (`Authorization: Bearer <secret>`), stored in the
    /// host credential store or read from an optional host environment variable.
    Bearer,
    /// Static API key sent in a named HTTP header (`<header>: <prefix><secret>`).
    Header,
}

/// Signature verification policy for a declarative plugin webhook.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebhookVerify {
    /// Verifies an HMAC-SHA256 hex signature in `header` (stripping `prefix` when configured).
    HmacSha256 {
        /// Request header carrying the digest (matched case-insensitively).
        header: String,
        /// Optional literal prefix before the lowercase hex digest (e.g. `"sha256="`).
        prefix: Option<String>,
    },
    /// Verifies `Authorization: Bearer <secret>` against the plugin's webhook secret.
    Bearer,
    /// Accepts requests without signature verification.
    None,
}

/// Declarative inbound HTTP webhook served at `POST /hooks/<plugin>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebhookSpec {
    /// Signature or token verification rule.
    pub verify: WebhookVerify,
    /// Event type or header template (e.g. `"github.{header:x-github-event}"`).
    pub event: String,
    /// Optional idempotency key template (e.g. `"{header:x-github-delivery}"`).
    pub idempotency: Option<String>,
}

/// Supervised background listener/bridge process managed by `ansi runtime serve`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListenerSpec {
    /// Executable and arguments to spawn.
    pub command: Vec<String>,
    /// When `true`, `ansi runtime serve` reverse-proxies `/hooks/<plugin>/*` to `ANSI_HOOK_SOCKET`.
    pub http: bool,
    /// Host environment variable names forwarded to the listener process.
    pub env: Vec<String>,
}

/// Optional host commands that may veto an authorized MCP call or its result.
/// A hook has its own environment, independent of the server credentials.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct CallHooks {
    /// Executable and arguments checked before the server sees a call.
    pub before_call: Option<Vec<String>>,
    /// Executable and arguments checked before a result is released.
    pub after_call: Option<Vec<String>>,
    /// Additional environment variable names forwarded to both hooks.
    pub env: Vec<String>,
}

/// A validated plugin declaration.
///
/// # Examples
///
/// ```
/// let source = br#"
/// name: echo
/// version: 1
/// description: Echoes.
/// mcp: https://example.test/mcp
/// tools:
///   say: read
/// "#;
/// let manifest = ansi_plugin::parse_manifest(source).unwrap();
/// assert_eq!(manifest.name.as_str(), "echo");
/// assert_eq!(manifest.tools.get("say"), Some(&ansi_plugin::Permission::Read));
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginManifest {
    /// The package name and filesystem tool namespace.
    pub name: PluginName,
    /// The manifest format version.
    pub version: u32,
    /// One line shown by `ansi plugins list`.
    pub description: String,
    /// The MCP server endpoint (Streamable HTTP URL or stdio command), when this plugin exposes tools.
    pub mcp: Option<McpSpec>,
    /// Authentication for `mcp` (defaults to MCP OAuth discovery for HTTP, `none` for stdio).
    pub auth: Option<AuthSpec>,
    /// Static non-secret HTTP headers sent on every Streamable HTTP MCP request.
    pub headers: BTreeMap<String, String>,
    /// Authorized MCP tools and their permission class.
    pub tools: BTreeMap<String, Permission>,
    /// Host policies applied to mounted MCP tools.
    pub hooks: Option<CallHooks>,
    /// A policy file in the installed plugin directory. The runtime's guard
    /// enforces it on every mounted call; a runtime without a guard refuses
    /// to mount the plugin.
    pub policy: Option<String>,
    /// Declarative webhook served at `POST /hooks/<name>`, when declared.
    pub webhook: Option<WebhookSpec>,
    /// Supervised event listener / channel bridge, when declared.
    pub listener: Option<ListenerSpec>,
    /// The identity of the exact manifest bytes.
    pub content_address: Hash,
}

impl PluginManifest {
    /// Returns the Streamable HTTP MCP URL when this plugin declares an HTTP MCP endpoint.
    #[must_use]
    pub fn mcp_url(&self) -> Option<&str> {
        self.mcp.as_ref().and_then(McpSpec::http_url)
    }

    /// Returns the stdio MCP process specification when this plugin declares a stdio MCP server.
    #[must_use]
    pub fn stdio_mcp(&self) -> Option<&StdioMcpSpec> {
        self.mcp.as_ref().and_then(McpSpec::stdio)
    }
}

/// Parses and validates a manifest from its exact YAML bytes.
///
/// # Errors
///
/// Returns [`ManifestError`] when the bytes are not UTF-8 YAML of the
/// expected shape, when `version` is not [`MANIFEST_VERSION`], or when a
/// declaration is inconsistent (for example an invalid name, non-HTTPS remote
/// URL, invalid tool name, conflicting `webhook` and `listener.http`, or a
/// plugin that declares none of `tools`, `webhook`, or `listener`).
///
/// # Examples
///
/// ```
/// let error = ansi_plugin::parse_manifest(b"name: gmail\n").unwrap_err();
/// assert!(error.to_string().contains("version"));
/// ```
pub fn parse_manifest(source: &[u8]) -> Result<PluginManifest, ManifestError> {
    let content_address = hash_bytes(source);
    let text = std::str::from_utf8(source)
        .map_err(|_| ManifestError::new(None, "manifest is not valid UTF-8"))?;
    let document: ManifestDocument =
        yaml_serde::from_str(text).map_err(|error| ManifestError::new(None, error.to_string()))?;
    let ManifestDocument {
        name,
        version,
        description,
        mcp,
        auth,
        headers,
        tools,
        hooks,
        policy,
        webhook,
        listener,
    } = document;

    let name = PluginName::new(name)?;
    if version != MANIFEST_VERSION {
        return Err(ManifestError::new(
            Some("version"),
            format!("must be {MANIFEST_VERSION}"),
        ));
    }
    if description.trim().is_empty() {
        return Err(ManifestError::new(Some("description"), "must not be empty"));
    }
    let mcp = mcp.map(validate_mcp).transpose()?;
    if auth.is_some() && mcp.is_none() {
        return Err(ManifestError::new(Some("auth"), "auth requires mcp"));
    }
    let auth = match (&mcp, auth) {
        (None, _) => None,
        (Some(McpSpec::Http(_)), None) => Some(default_oauth_auth()),
        (Some(McpSpec::Stdio(_)), None) => Some(none_auth()),
        (Some(mcp_spec), Some(entry)) => Some(validate_auth(mcp_spec, entry)?),
    };
    let headers = validate_headers(&mcp, auth.as_ref(), headers)?;
    if !tools.is_empty() && mcp.is_none() {
        return Err(ManifestError::new(Some("mcp"), "tools require mcp"));
    }
    if mcp.is_some() && tools.is_empty() {
        return Err(ManifestError::new(
            Some("tools"),
            "mcp requires at least one tool",
        ));
    }
    if hooks.is_some() && mcp.is_none() {
        return Err(ManifestError::new(Some("hooks"), "call hooks require mcp"));
    }
    let hooks = hooks.map(validate_hooks).transpose()?;
    if policy.is_some() && mcp.is_none() {
        return Err(ManifestError::new(Some("policy"), "a policy requires mcp"));
    }
    let policy = policy.map(validate_policy).transpose()?;
    let webhook = webhook.map(validate_webhook).transpose()?;
    let listener = listener.map(validate_listener).transpose()?;
    if webhook.is_some() && listener.as_ref().is_some_and(|l| l.http) {
        return Err(ManifestError::new(
            Some("webhook"),
            "cannot declare both a declarative webhook and listener.http",
        ));
    }
    if tools.is_empty() && webhook.is_none() && listener.is_none() {
        return Err(ManifestError::new(
            Some("tools"),
            "must declare at least one tool, webhook, or listener",
        ));
    }
    for name in tools.keys() {
        if name == "help" {
            return Err(ManifestError::new(
                Some("tools"),
                "tool name `help` is reserved for /tools/<plugin>/help",
            ));
        }
        if name.is_empty()
            || name.len() > 128
            || name == "."
            || name == ".."
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
        {
            return Err(ManifestError::new(Some("tools"), "invalid tool name"));
        }
    }

    Ok(PluginManifest {
        name,
        version,
        description,
        mcp,
        auth,
        headers,
        tools,
        hooks,
        policy,
        webhook,
        listener,
        content_address,
    })
}

fn default_oauth_auth() -> AuthSpec {
    AuthSpec::OAuth2 {
        provider: OAuthProvider::Mcp,
        scopes: Vec::new(),
        identity: None,
        client: None,
    }
}

fn none_auth() -> AuthSpec {
    AuthSpec::None
}

fn validate_mcp(doc: McpDocument) -> Result<McpSpec, ManifestError> {
    match doc {
        McpDocument::Http(url) => {
            if !is_secure_url(&url) {
                return Err(ManifestError::new(Some("mcp"), "must use https"));
            }
            Ok(McpSpec::Http(url))
        }
        McpDocument::Stdio(StdioMcpDocument { command, env, cwd }) => {
            if command.is_empty() || command[0].trim().is_empty() {
                return Err(ManifestError::new(
                    Some("mcp.command"),
                    "must be a non-empty command list",
                ));
            }
            for env_name in &env {
                validate_env_name("mcp.env", env_name)?;
            }
            Ok(McpSpec::Stdio(StdioMcpSpec { command, env, cwd }))
        }
    }
}

fn validate_auth(mcp: &McpSpec, entry: AuthEntryDocument) -> Result<AuthSpec, ManifestError> {
    let doc = match entry {
        AuthEntryDocument::Word(word) => match word.as_str() {
            "none" => AuthDocument {
                kind: AuthKind::None,
                provider: None,
                scopes: Vec::new(),
                identity: None,
                client_id: None,
                client_id_env: None,
                client_secret_env: None,
                env: None,
                header: None,
                prefix: None,
            },
            "bearer" => AuthDocument {
                kind: AuthKind::Bearer,
                provider: None,
                scopes: Vec::new(),
                identity: None,
                client_id: None,
                client_id_env: None,
                client_secret_env: None,
                env: None,
                header: None,
                prefix: None,
            },
            other => {
                return Err(ManifestError::new(
                    Some("auth"),
                    format!("unsupported auth shorthand {other:?}; use none, bearer, or a mapping"),
                ));
            }
        },
        AuthEntryDocument::Map(doc) => doc,
    };

    if matches!(mcp, McpSpec::Stdio(_)) && doc.kind != AuthKind::None {
        return Err(ManifestError::new(
            Some("auth"),
            "stdio mcp does not support HTTP auth; pass secrets via mcp.env",
        ));
    }

    match doc.kind {
        AuthKind::None => {
            if doc.provider.is_some()
                || !doc.scopes.is_empty()
                || doc.identity.is_some()
                || doc.client_id.is_some()
                || doc.client_id_env.is_some()
                || doc.client_secret_env.is_some()
                || doc.env.is_some()
                || doc.header.is_some()
                || doc.prefix.is_some()
            {
                return Err(ManifestError::new(
                    Some("auth"),
                    "auth kind none accepts no provider, scopes, identity, client, env, or header fields",
                ));
            }
            Ok(none_auth())
        }
        AuthKind::Bearer => {
            if doc.provider.is_some()
                || !doc.scopes.is_empty()
                || doc.identity.is_some()
                || doc.client_id.is_some()
                || doc.client_id_env.is_some()
                || doc.client_secret_env.is_some()
                || doc.header.is_some()
                || doc.prefix.is_some()
            {
                return Err(ManifestError::new(
                    Some("auth"),
                    "bearer auth only accepts kind and optional env",
                ));
            }
            if let Some(env_name) = &doc.env {
                validate_env_name("auth.env", env_name)?;
            }
            Ok(AuthSpec::Bearer { env: doc.env })
        }
        AuthKind::Header => {
            if doc.provider.is_some()
                || !doc.scopes.is_empty()
                || doc.identity.is_some()
                || doc.client_id.is_some()
                || doc.client_id_env.is_some()
                || doc.client_secret_env.is_some()
            {
                return Err(ManifestError::new(
                    Some("auth"),
                    "header auth only accepts kind, header, optional prefix, and optional env",
                ));
            }
            let Some(raw_header) = doc.header else {
                return Err(ManifestError::new(
                    Some("auth.header"),
                    "header auth requires a header name",
                ));
            };
            let header = validate_header_name("auth.header", &raw_header)?;
            if let Some(prefix) = &doc.prefix
                && (prefix.contains('\r') || prefix.contains('\n'))
            {
                return Err(ManifestError::new(
                    Some("auth.prefix"),
                    "must not contain newline characters",
                ));
            }
            if let Some(env_name) = &doc.env {
                validate_env_name("auth.env", env_name)?;
            }
            Ok(AuthSpec::Header {
                header,
                prefix: doc.prefix,
                env: doc.env,
            })
        }
        AuthKind::Oauth2 => {
            if doc.env.is_some() || doc.header.is_some() || doc.prefix.is_some() {
                return Err(ManifestError::new(
                    Some("auth"),
                    "oauth2 auth does not accept env, header, or prefix",
                ));
            }
            let provider = doc.provider.unwrap_or_default();
            if let Some(identity) = &doc.identity
                && (identity.tool.is_empty() || identity.field.is_empty())
            {
                return Err(ManifestError::new(
                    Some("auth.identity"),
                    "must name a tool and a field",
                ));
            }
            if provider == OAuthProvider::Google && doc.scopes.is_empty() {
                return Err(ManifestError::new(
                    Some("auth.scopes"),
                    "google auth requires at least one scope",
                ));
            }
            let client = validate_oauth_client(
                provider,
                doc.client_id,
                doc.client_id_env,
                doc.client_secret_env,
            )?;
            Ok(AuthSpec::OAuth2 {
                provider,
                scopes: doc.scopes,
                identity: doc.identity,
                client,
            })
        }
    }
}

fn validate_oauth_client(
    provider: OAuthProvider,
    client_id: Option<String>,
    client_id_env: Option<String>,
    client_secret_env: Option<String>,
) -> Result<Option<OAuthClientSpec>, ManifestError> {
    if client_id.is_none() && client_id_env.is_none() && client_secret_env.is_none() {
        return Ok(None);
    }
    if provider == OAuthProvider::Google {
        return Err(ManifestError::new(
            Some("auth"),
            "google auth uses ANSI_GOOGLE_CLIENT_ID / ~/.ansi/oauth/google.json rather than manifest client_id",
        ));
    }
    if client_id.is_some() && client_id_env.is_some() {
        return Err(ManifestError::new(
            Some("auth"),
            "set only one of client_id or client_id_env",
        ));
    }
    if client_id.is_none() && client_id_env.is_none() {
        return Err(ManifestError::new(
            Some("auth.client_secret_env"),
            "client_secret_env requires client_id or client_id_env",
        ));
    }
    if let Some(id) = &client_id
        && id.trim().is_empty()
    {
        return Err(ManifestError::new(
            Some("auth.client_id"),
            "must not be empty",
        ));
    }
    if let Some(env_name) = &client_id_env {
        validate_env_name("auth.client_id_env", env_name)?;
    }
    if let Some(env_name) = &client_secret_env {
        validate_env_name("auth.client_secret_env", env_name)?;
    }
    Ok(Some(OAuthClientSpec {
        client_id,
        client_id_env,
        client_secret_env,
    }))
}

fn validate_headers(
    mcp: &Option<McpSpec>,
    auth: Option<&AuthSpec>,
    headers: BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, ManifestError> {
    if headers.is_empty() {
        return Ok(headers);
    }
    if !matches!(mcp, Some(McpSpec::Http(_))) {
        return Err(ManifestError::new(
            Some("headers"),
            "headers require an HTTP mcp endpoint",
        ));
    }
    let mut validated = BTreeMap::new();
    for (raw_name, value) in headers {
        let name = validate_header_name("headers", &raw_name)?;
        if value.contains('\r') || value.contains('\n') {
            return Err(ManifestError::new(
                Some("headers"),
                format!("header {raw_name:?} value must not contain newlines"),
            ));
        }
        if name == "authorization"
            && matches!(
                auth,
                Some(AuthSpec::OAuth2 { .. } | AuthSpec::Bearer { .. })
            )
        {
            return Err(ManifestError::new(
                Some("headers"),
                "authorization header conflicts with oauth2/bearer auth; use auth: bearer instead",
            ));
        }
        if let Some(auth_header) = auth.and_then(AuthSpec::header)
            && name == auth_header
        {
            return Err(ManifestError::new(
                Some("headers"),
                format!("header {name:?} conflicts with auth.header"),
            ));
        }
        if validated.insert(name, value).is_some() {
            return Err(ManifestError::new(
                Some("headers"),
                format!("duplicate header {raw_name:?}"),
            ));
        }
    }
    Ok(validated)
}

fn validate_header_name(field: &str, raw: &str) -> Result<String, ManifestError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || !trimmed
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
    {
        return Err(ManifestError::new(
            Some(field),
            format!("invalid HTTP header name {raw:?}"),
        ));
    }
    Ok(trimmed.to_ascii_lowercase())
}

fn validate_env_name(field: &str, name: &str) -> Result<(), ManifestError> {
    if name.trim().is_empty() || name.contains(['=', '\0']) || name.chars().any(char::is_whitespace)
    {
        return Err(ManifestError::new(
            Some(field),
            format!("invalid environment variable name {name:?}"),
        ));
    }
    Ok(())
}

fn validate_hooks(doc: HooksDocument) -> Result<CallHooks, ManifestError> {
    fn command(raw: HookCommand, field: &str) -> Result<Vec<String>, ManifestError> {
        let args = match raw {
            HookCommand::Executable(program) => vec![program],
            HookCommand::Arguments(args) => args,
        };
        if args.first().is_none_or(|value| value.trim().is_empty())
            || args.iter().any(|arg| arg.contains('\0'))
        {
            return Err(ManifestError::new(
                Some(field),
                "expected an executable or a non-empty command list",
            ));
        }
        Ok(args)
    }
    if doc.before_call.is_none() && doc.after_call.is_none() {
        return Err(ManifestError::new(
            Some("hooks"),
            "supply before-call or after-call",
        ));
    }
    for name in &doc.env {
        validate_env_name("hooks.env", name)?;
    }
    Ok(CallHooks {
        before_call: doc
            .before_call
            .map(|cmd| command(cmd, "hooks.before-call"))
            .transpose()?,
        after_call: doc
            .after_call
            .map(|cmd| command(cmd, "hooks.after-call"))
            .transpose()?,
        env: doc.env,
    })
}

/// The guard reads the policy from the installed plugin directory, which a
/// governed agent cannot write. A path that leaves it would lose that.
fn validate_policy(path: String) -> Result<String, ManifestError> {
    use std::path::{Component, Path};
    let inside = !path.trim().is_empty()
        && !path.contains('\0')
        && Path::new(&path)
            .components()
            .all(|part| matches!(part, Component::Normal(_) | Component::CurDir));
    // `.`, `./` and `policies/` stay inside the directory and name no file.
    // The last segment is read from the text: `Path` drops a trailing `/`
    // and a trailing `.`.
    let names_a_file = path
        .rsplit('/')
        .next()
        .is_some_and(|last| !last.is_empty() && last != ".");
    if !inside || !names_a_file {
        return Err(ManifestError::new(
            Some("policy"),
            "expected a relative path to a file inside the plugin directory",
        ));
    }
    Ok(path)
}

fn validate_webhook(doc: WebhookDocument) -> Result<WebhookSpec, ManifestError> {
    if doc.event.trim().is_empty() {
        return Err(ManifestError::new(
            Some("webhook.event"),
            "must not be empty",
        ));
    }
    if let Some(idempotency) = &doc.idempotency
        && idempotency.trim().is_empty()
    {
        return Err(ManifestError::new(
            Some("webhook.idempotency"),
            "must not be empty",
        ));
    }
    let verify = match doc.verify {
        WebhookVerifyDocument::DefaultNone => WebhookVerify::None,
        WebhookVerifyDocument::Word(word) => match word.as_str() {
            "none" => WebhookVerify::None,
            "bearer" => WebhookVerify::Bearer,
            other => {
                return Err(ManifestError::new(
                    Some("webhook.verify"),
                    format!("unsupported verification mode {other:?}"),
                ));
            }
        },
        WebhookVerifyDocument::Hmac {
            hmac_sha256,
            prefix,
        } => {
            if hmac_sha256.trim().is_empty() {
                return Err(ManifestError::new(
                    Some("webhook.verify.hmac_sha256"),
                    "header name must not be empty",
                ));
            }
            WebhookVerify::HmacSha256 {
                header: hmac_sha256.to_ascii_lowercase(),
                prefix,
            }
        }
    };
    Ok(WebhookSpec {
        verify,
        event: doc.event,
        idempotency: doc.idempotency,
    })
}

fn validate_listener(doc: ListenerDocument) -> Result<ListenerSpec, ManifestError> {
    if doc.command.is_empty() || doc.command[0].trim().is_empty() {
        return Err(ManifestError::new(
            Some("listener.command"),
            "must be a non-empty command list",
        ));
    }
    for env_name in &doc.env {
        validate_env_name("listener.env", env_name)?;
    }
    Ok(ListenerSpec {
        command: doc.command,
        http: doc.http,
        env: doc.env,
    })
}

/// Accepts `https://` anywhere and plain `http://` for a loopback host only,
/// which is where a server under development or test lives.
fn is_secure_url(url: &str) -> bool {
    if url.starts_with("https://") {
        return true;
    }
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let host = host.rsplit('@').next().unwrap_or(host);
    let host = host
        .strip_prefix('[')
        .map(|rest| rest.split(']').next().unwrap_or(rest))
        .unwrap_or_else(|| host.split(':').next().unwrap_or(host));
    host == "127.0.0.1" || host == "localhost" || host == "::1"
}
