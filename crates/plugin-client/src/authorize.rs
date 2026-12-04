//! Connecting an account: one authorization code flow with PKCE through the
//! system browser and a loopback redirect, for a server that publishes its
//! own metadata and registers clients dynamically, and for Google, whose
//! endpoints are fixed and whose client ansi registers once for everyone.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use ansi_plugin::OAuthProvider;
use rmcp::transport::auth::{
    AuthorizationManager, AuthorizationMetadata, AuthorizationMetadataSource, OAuthClientConfig,
    StoredCredentials,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::credentials::PendingCredentialStore;

const CALLBACK_TIMEOUT: Duration = Duration::from_secs(300);
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);

/// The redirect a manager built only to refresh is configured with; no
/// browser is ever sent there.
pub const PLACEHOLDER_REDIRECT: &str = "http://127.0.0.1/callback";

/// The scopes that let ansi ask Google who signed in.
pub const GOOGLE_IDENTITY_SCOPES: [&str; 2] = ["openid", "email"];

const GOOGLE_USERINFO_URL: &str = "https://openidconnect.googleapis.com/v1/userinfo";

/// The registration ansi ships for Google, so a person only signs in.
///
/// A desktop client's secret is not confidential in Google's model; the
/// loopback redirect and PKCE are what bind the flow to this machine. Empty
/// until the maintained client exists.
const BUNDLED_GOOGLE_CLIENT: Option<(&str, Option<&str>)> = None;

/// Why an authorization step failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OAuthError {
    message: String,
}

impl OAuthError {
    /// Builds an OAuth error with a human-readable diagnostic message.
    pub fn new(message: impl Into<String>) -> Self {
        OAuthError {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for OAuthError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for OAuthError {}

/// Lets `?` carry a lower-level failure into [`OAuthError`] as its message.
macro_rules! oautherror_from {
    ($($error:ty),* $(,)?) => {$(
        impl From<$error> for OAuthError {
            fn from(error: $error) -> Self {
                Self::new(error.to_string())
            }
        }
    )*};
}

oautherror_from!(
    rmcp::transport::auth::AuthError,
    reqwest::Error,
    std::io::Error,
    tokio::task::JoinError
);

/// The OAuth client a provider knows ansi as.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Registration {
    /// The client id.
    pub client_id: String,
    /// The client secret, when the provider issued one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
}

/// What a server's metadata says about authorizing against it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveryMetadata {
    /// Where the browser is sent.
    pub authorization_url: String,
    /// Where codes and refresh tokens are exchanged.
    pub token_url: String,
    /// Where a client registers itself, when the server allows that.
    pub registration_endpoint: Option<String>,
    /// The scopes the server advertises.
    pub scopes_supported: Vec<String>,
}

/// What a completed flow produced.
#[derive(Clone, Debug)]
pub struct Authorized {
    /// The tokens and grants, as rmcp stores them.
    pub credentials: StoredCredentials,
    /// The client the tokens were issued to.
    pub registration: Registration,
}

impl Authorized {
    /// Returns the bearer access token secret when the authorization flow produced one.
    #[must_use]
    pub fn access_token(&self) -> Option<&str> {
        use oauth2::TokenResponse as _;
        self.credentials
            .token_response
            .as_ref()
            .map(|token| token.access_token().secret().as_str())
    }
}

/// Google's fixed authorization endpoints.
pub fn google_metadata() -> AuthorizationMetadata {
    serde_json::from_value(serde_json::json!({
        "authorization_endpoint": "https://accounts.google.com/o/oauth2/v2/auth",
        "token_endpoint": "https://oauth2.googleapis.com/token",
        "issuer": "https://accounts.google.com",
        "response_types_supported": ["code"],
        "code_challenge_methods_supported": ["S256"],
    }))
    .expect("Google's metadata is well formed")
}

/// Finds Google's registration.
///
/// A contributor's override wins: `ANSI_GOOGLE_CLIENT_ID` and
/// `ANSI_GOOGLE_CLIENT_SECRET`, then `~/.ansi/oauth/google.json` holding
/// `client_id` and `client_secret`. Otherwise the bundled registration.
///
/// # Errors
///
/// Returns [`OAuthError`] naming the override locations when nothing is
/// bundled and no override is set.
pub fn google_registration() -> Result<Registration, OAuthError> {
    if let Ok(client_id) = std::env::var("ANSI_GOOGLE_CLIENT_ID")
        && !client_id.is_empty()
    {
        let client_secret = std::env::var("ANSI_GOOGLE_CLIENT_SECRET")
            .ok()
            .filter(|secret| !secret.is_empty());
        return Ok(Registration {
            client_id,
            client_secret,
        });
    }
    let path = registration_path();
    if let Some(path) = &path
        && let Ok(bytes) = std::fs::read(path)
    {
        return serde_json::from_slice(&bytes)
            .map_err(|error| OAuthError::new(format!("{}: {error}", path.display())));
    }
    if let Some((client_id, client_secret)) = BUNDLED_GOOGLE_CLIENT {
        return Ok(Registration {
            client_id: client_id.to_owned(),
            client_secret: client_secret.map(str::to_owned),
        });
    }
    let location = path
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "~/.ansi/oauth/google.json".to_owned());
    Err(OAuthError::new(format!(
        "this build of ansi ships no OAuth client for Google; set ANSI_GOOGLE_CLIENT_ID and ANSI_GOOGLE_CLIENT_SECRET, or write {location} with client_id and client_secret"
    )))
}

fn registration_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    if home.is_empty() {
        return None;
    }
    Some(
        PathBuf::from(home)
            .join(".ansi")
            .join("oauth")
            .join("google.json"),
    )
}

/// Reads a server's authorization metadata.
///
/// # Errors
///
/// Returns [`OAuthError`] when the server publishes none or it cannot be
/// fetched.
pub async fn discover(server_url: &str) -> Result<DiscoveryMetadata, OAuthError> {
    let manager = AuthorizationManager::new(server_url).await?;
    let (metadata, _manager) = resolve(manager).await?;
    Ok(metadata)
}

/// Runs the authorization code flow and returns what it produced.
///
/// For `mcp`, the metadata is discovered and the client registers
/// dynamically unless `registration` is supplied. For `google`, the
/// endpoints are fixed, `registration` is required, and offline access is
/// requested so a refresh token comes back. The browser is opened, or the
/// URL printed to `prompt`, and the redirect is taken on a loopback
/// listener.
///
/// # Errors
///
/// Returns [`OAuthError`] when the server publishes no metadata, offers no
/// registration endpoint and none was supplied, refuses the registration or
/// the exchange, or the redirect does not arrive.
pub async fn authorize(
    provider: OAuthProvider,
    server_url: &str,
    registration: Option<&Registration>,
    scopes: &[String],
    open_browser: &dyn Fn(&str) -> bool,
    prompt: &mut dyn Write,
) -> Result<Authorized, OAuthError> {
    match provider {
        OAuthProvider::Google => {
            authorize_fixed(
                google_metadata(),
                Offline::Requested,
                server_url,
                registration,
                scopes,
                open_browser,
                prompt,
            )
            .await
        }
        OAuthProvider::Mcp => {
            authorize_discovered(server_url, registration, scopes, open_browser, prompt).await
        }
    }
}

/// Whether the authorization request asks for a refresh token the way
/// Google requires, with `access_type=offline` and a forced consent screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Offline {
    /// Append Google's offline parameters.
    Requested,
    /// Send the request as the metadata describes it.
    NotRequested,
}

/// Runs the flow against fixed endpoints with a supplied registration.
///
/// # Errors
///
/// As [`authorize`].
pub async fn authorize_fixed(
    metadata: AuthorizationMetadata,
    offline: Offline,
    server_url: &str,
    registration: Option<&Registration>,
    scopes: &[String],
    open_browser: &dyn Fn(&str) -> bool,
    prompt: &mut dyn Write,
) -> Result<Authorized, OAuthError> {
    let Some(registration) = registration else {
        return Err(OAuthError::new(
            "this provider registers no clients dynamically; a registration is required",
        ));
    };
    let mut manager = AuthorizationManager::new(server_url).await?;
    manager.set_metadata(metadata);
    run_flow(
        manager,
        Some(registration),
        None,
        offline,
        scopes,
        open_browser,
        prompt,
    )
    .await
}

/// Runs the flow against a server's discovered metadata, registering the
/// client dynamically unless one is supplied.
///
/// # Errors
///
/// As [`authorize`].
pub async fn authorize_discovered(
    server_url: &str,
    registration: Option<&Registration>,
    scopes: &[String],
    open_browser: &dyn Fn(&str) -> bool,
    prompt: &mut dyn Write,
) -> Result<Authorized, OAuthError> {
    let manager = AuthorizationManager::new(server_url).await?;
    let (metadata, manager) = resolve(manager).await?;
    let effective_scopes = if scopes.is_empty() {
        metadata.scopes_supported.as_slice()
    } else {
        scopes
    };
    run_flow(
        manager,
        registration,
        metadata.registration_endpoint,
        Offline::NotRequested,
        effective_scopes,
        open_browser,
        prompt,
    )
    .await
}

async fn run_flow(
    mut manager: AuthorizationManager,
    registration: Option<&Registration>,
    registration_endpoint: Option<String>,
    offline: Offline,
    scopes: &[String],
    open_browser: &dyn Fn(&str) -> bool,
    prompt: &mut dyn Write,
) -> Result<Authorized, OAuthError> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .map_err(|error| OAuthError::new(format!("cannot listen for the redirect: {error}")))?;
    let port = listener.local_addr()?.port();
    let redirect_uri = format!("http://127.0.0.1:{port}/callback");
    let mut scope_refs = Vec::with_capacity(scopes.len());
    for scope in scopes {
        scope_refs.push(scope.as_str());
    }
    let pending = PendingCredentialStore::default();
    manager.set_credential_store(pending.clone());
    manager.set_allow_missing_issuer(true);

    let registration = match registration {
        Some(registration) => {
            let mut config = OAuthClientConfig::new(&registration.client_id, &redirect_uri)
                .with_scopes(scopes.to_vec());
            if let Some(secret) = &registration.client_secret {
                config = config.with_client_secret(secret);
            }
            manager.configure_client(config)?;
            registration.clone()
        }
        None => {
            if registration_endpoint.is_none() {
                return Err(OAuthError::new(
                    "the server registers no clients dynamically and no registration was supplied; this plugin needs an OAuth client registered with the service",
                ));
            }
            let config = manager
                .register_client("ansi", &redirect_uri, &scope_refs)
                .await
                .map_err(|error| OAuthError::new(format!("registration failed: {error}")))?;
            Registration {
                client_id: config.client_id,
                client_secret: config.client_secret,
            }
        }
    };

    let mut url = manager.get_authorization_url(&scope_refs).await?;
    match offline {
        Offline::Requested => url.push_str("&access_type=offline&prompt=consent"),
        Offline::NotRequested => {}
    }
    let Some(state) = state_of(&url) else {
        return Err(OAuthError::new("the authorization URL carries no state"));
    };
    if open_browser(&url) {
        let _written = writeln!(prompt, "Opening your browser to authorize…");
    } else {
        let _written = writeln!(prompt, "Open this URL in your browser to authorize:\n{url}");
    }
    let _flushed = prompt.flush();
    let expected_state = state.clone();
    let callback =
        tokio::task::spawn_blocking(move || wait_for_callback(&listener, &expected_state))
            .await??;
    manager
        .exchange_code_for_token_with_issuer(&callback.code, &state, callback.issuer.as_deref())
        .await
        .map_err(|error| OAuthError::new(format!("the code exchange failed: {error}")))?;
    let Some(credentials) = pending.take() else {
        return Err(OAuthError::new("the exchange saved no credentials"));
    };
    Ok(Authorized {
        credentials,
        registration,
    })
}

/// Asks Google who the bearer belongs to.
///
/// # Errors
///
/// Returns [`OAuthError`] when the call fails or the answer names no email.
pub async fn google_identity(access_token: &str) -> Result<String, OAuthError> {
    identity_at(GOOGLE_USERINFO_URL, "email", access_token).await
}

/// Asks an endpoint who the bearer belongs to, reading one field.
///
/// # Errors
///
/// Returns [`OAuthError`] when the call fails or the answer lacks the field.
pub async fn identity_at(url: &str, field: &str, access_token: &str) -> Result<String, OAuthError> {
    let client = reqwest::Client::builder().timeout(HTTP_TIMEOUT).build()?;
    let response = client
        .get(url)
        .bearer_auth(access_token)
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|error| OAuthError::new(format!("the identity request failed: {error}")))?;
    let status = response.status();
    let text = response.text().await?;
    if !status.is_success() {
        return Err(OAuthError::new(format!(
            "the identity request returned {}: {}",
            status.as_u16(),
            text.trim()
        )));
    }
    let value: Value = serde_json::from_str(&text)
        .map_err(|error| OAuthError::new(format!("the identity response is not JSON: {error}")))?;
    let Some(Value::String(account)) = value.get(field) else {
        return Err(OAuthError::new(format!(
            "the identity response has no {field} field"
        )));
    };
    Ok(account.clone())
}

async fn resolve(
    mut manager: AuthorizationManager,
) -> Result<(DiscoveryMetadata, AuthorizationManager), OAuthError> {
    let resolution = manager
        .resolve_metadata()
        .await
        .map_err(|error| OAuthError::new(format!("discovery failed: {error}")))?;
    let discovered = match resolution.source {
        AuthorizationMetadataSource::ProtectedResourceMetadata
        | AuthorizationMetadataSource::AuthorizationServerMetadata => true,
        AuthorizationMetadataSource::LegacyEndpointFallback => false,
        _ => resolution.source.is_discovered(),
    };
    if !discovered {
        return Err(OAuthError::new(
            "the server publishes no authorization metadata",
        ));
    }
    let metadata = DiscoveryMetadata {
        authorization_url: resolution.metadata.authorization_endpoint.clone(),
        token_url: resolution.metadata.token_endpoint.clone(),
        registration_endpoint: resolution.metadata.registration_endpoint.clone(),
        scopes_supported: resolution
            .metadata
            .scopes_supported
            .clone()
            .unwrap_or_default(),
    };
    manager.set_metadata(resolution.metadata);
    Ok((metadata, manager))
}

/// Opens a URL in the system browser and reports whether that worked.
pub fn open_in_browser(url: &str) -> bool {
    let program = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    Command::new(program)
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

/// Parameters returned on the OAuth loopback redirect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RedirectCallback {
    /// The authorization code.
    pub code: String,
    /// The RFC 9207 authorization server issuer (`iss`), when present.
    pub issuer: Option<String>,
}

/// Blocks on the loopback listener until the redirect carrying the code for
/// `state` arrives, answering the browser on the way.
///
/// # Errors
///
/// Returns [`OAuthError`] when the wait times out, the provider reports an
/// error, the state mismatches, or the redirect carries no code.
pub fn wait_for_code(listener: &TcpListener, state: &str) -> Result<String, OAuthError> {
    wait_for_callback(listener, state).map(|callback| callback.code)
}

/// Blocks on the loopback listener until the redirect for `state` arrives,
/// preserving the optional RFC 9207 `iss` parameter.
///
/// # Errors
///
/// Returns [`OAuthError`] when the wait times out, the provider reports an
/// error, the state mismatches, or the redirect carries no code.
pub fn wait_for_callback(
    listener: &TcpListener,
    state: &str,
) -> Result<RedirectCallback, OAuthError> {
    wait_for_callback_at(listener, "/callback", state)
}

/// Like [`wait_for_callback`], matching a caller-specified redirect path such
/// as `"/auth/callback"`.
///
/// # Errors
///
/// Returns [`OAuthError`] when the wait times out, the provider reports an
/// error, the state mismatches, or the redirect carries no code.
pub fn wait_for_callback_at(
    listener: &TcpListener,
    expected_path: &str,
    state: &str,
) -> Result<RedirectCallback, OAuthError> {
    let deadline = SystemTime::now() + CALLBACK_TIMEOUT;
    loop {
        if SystemTime::now() > deadline {
            return Err(OAuthError::new(
                "no authorization arrived within five minutes",
            ));
        }
        let Ok((stream, _address)) = listener.accept() else {
            continue;
        };
        let _timeout = stream.set_read_timeout(Some(Duration::from_secs(10)));
        match handle_redirect(stream, expected_path, state) {
            Ok(Some(callback)) => return Ok(callback),
            Ok(None) => continue,
            Err(error) => return Err(error),
        }
    }
}

fn handle_redirect(
    mut stream: TcpStream,
    expected_path: &str,
    state: &str,
) -> Result<Option<RedirectCallback>, OAuthError> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    let _read = reader.read_line(&mut request_line);
    let mut parts = request_line.split_whitespace();
    let _method = parts.next();
    let Some(target) = parts.next() else {
        respond(&mut stream, 400, "Bad request.");
        return Ok(None);
    };
    let Some((path, query)) = target.split_once('?') else {
        respond(&mut stream, 404, "Not the redirect.");
        return Ok(None);
    };
    if path != expected_path {
        respond(&mut stream, 404, "Not the redirect.");
        return Ok(None);
    }
    let mut code = None;
    let mut received_state = None;
    let mut issuer = None;
    let mut error = None;
    for (key, value) in parse_query(query) {
        match key.as_str() {
            "code" => code = Some(value),
            "state" => received_state = Some(value),
            "iss" => issuer = Some(value),
            "error" => error = Some(value),
            _ => {}
        }
    }
    if let Some(error) = error {
        respond(
            &mut stream,
            200,
            "Authorization was refused. You can close this tab.",
        );
        return Err(OAuthError::new(format!("the provider reported: {error}")));
    }
    if received_state.as_deref() != Some(state) {
        respond(
            &mut stream,
            400,
            "The state does not match. Try again from the terminal.",
        );
        return Err(OAuthError::new("the redirect's state does not match"));
    }
    let Some(code) = code else {
        respond(&mut stream, 400, "No code arrived.");
        return Err(OAuthError::new("the redirect carried no code"));
    };
    respond(
        &mut stream,
        200,
        "Connected. You can close this tab and return to the terminal.",
    );
    Ok(Some(RedirectCallback { code, issuer }))
}

fn respond(stream: &mut TcpStream, status: u16, text: &str) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        _ => "Not Found",
    };
    let body = format!(
        "<!doctype html><html><body style=\"font-family: sans-serif; margin: 3em\"><p>{text}</p></body></html>"
    );
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _written = stream.write_all(response.as_bytes());
    let _flushed = stream.flush();
}

fn state_of(url: &str) -> Option<String> {
    let (_base, query) = url.split_once('?')?;
    for (key, value) in parse_query(query) {
        if key == "state" {
            return Some(value);
        }
    }
    None
}

/// Splits a query string into decoded pairs.
pub fn parse_query(query: &str) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    for part in query.split('&') {
        if part.is_empty() {
            continue;
        }
        let (key, value) = part.split_once('=').unwrap_or((part, ""));
        pairs.push((percent_decode(key), percent_decode(value)));
    }
    pairs
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == b'+' {
            output.push(b' ');
            index += 1;
            continue;
        }
        if byte == b'%' && index + 2 < bytes.len() {
            let hex = &text[index + 1..index + 3];
            if let Ok(value) = u8::from_str_radix(hex, 16) {
                output.push(value);
                index += 3;
                continue;
            }
        }
        output.push(byte);
        index += 1;
    }
    String::from_utf8_lossy(&output).into_owned()
}
