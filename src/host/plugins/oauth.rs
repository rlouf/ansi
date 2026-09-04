//! OAuth 2.0 for plugins: authorization code with PKCE through the system
//! browser and a loopback redirect, token refresh, and account identity.
//!
//! The person sees only the provider's consent screen. The registration the
//! flow uses comes from the environment or a file the person controls until
//! a maintained one ships with ansi.

use std::fmt;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ansi_plugin::OAuthProvider;
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

const CALLBACK_TIMEOUT: Duration = Duration::from_secs(300);
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_BODY_BYTES: u64 = 1024 * 1024;

/// Why an OAuth step failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OAuthError {
    message: String,
}

impl OAuthError {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        OAuthError {
            message: message.into(),
        }
    }
}

impl fmt::Display for OAuthError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for OAuthError {}

/// The OAuth client ansi presents to the provider.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Registration {
    /// The client id.
    pub client_id: String,
    /// The client secret, when the provider issued one; a desktop client's
    /// secret is not confidential and travels with the credential.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
}

/// Where a provider's flow goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoints {
    /// The authorization page the browser opens.
    pub authorize_url: String,
    /// The token endpoint for the code exchange and refresh.
    pub token_url: String,
    /// A GET that names the account behind a token.
    pub identity_url: String,
    /// The field of that response holding the account name.
    pub identity_field: String,
}

impl Endpoints {
    /// Returns the fixed endpoints of a provider that publishes no
    /// discovery metadata; a discovered provider has none here.
    pub fn of(provider: OAuthProvider) -> Option<Self> {
        match provider {
            OAuthProvider::Mcp => None,
            OAuthProvider::Google => Some(Endpoints {
                authorize_url: "https://accounts.google.com/o/oauth2/v2/auth".to_owned(),
                token_url: "https://oauth2.googleapis.com/token".to_owned(),
                identity_url: "https://gmail.googleapis.com/gmail/v1/users/me/profile".to_owned(),
                identity_field: "emailAddress".to_owned(),
            }),
        }
    }
}

/// Tokens a flow produced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Authorized {
    /// The bearer.
    pub access_token: String,
    /// The refresh token, when the provider issued one.
    pub refresh_token: Option<String>,
    /// When the bearer expires, as seconds since the Unix epoch.
    pub expires_at: Option<u64>,
    /// The scopes actually granted.
    pub scopes: Vec<String>,
}

/// The registration ansi ships for Google, so a person only signs in.
///
/// A desktop client's secret is not confidential in Google's model; the
/// loopback redirect and PKCE are what bind the flow to this machine. Empty
/// until the maintained client exists; then every install just signs in.
const BUNDLED_GOOGLE_CLIENT: Option<(&str, Option<&str>)> = None;

/// Finds the registration for a provider.
///
/// A contributor's override wins: the environment (`ANSI_GOOGLE_CLIENT_ID`
/// and `ANSI_GOOGLE_CLIENT_SECRET` for Google), then
/// `~/.ansi/oauth/google.json` holding `client_id` and `client_secret`.
/// Otherwise the registration bundled with ansi is used.
///
/// # Errors
///
/// Returns [`OAuthError`] naming the override locations when nothing is
/// bundled and no override is set.
pub fn registration(provider: OAuthProvider) -> Result<Registration, OAuthError> {
    let (id_variable, secret_variable, file_name) = match provider {
        OAuthProvider::Google => (
            "ANSI_GOOGLE_CLIENT_ID",
            "ANSI_GOOGLE_CLIENT_SECRET",
            "google.json",
        ),
        OAuthProvider::Mcp => {
            return Err(OAuthError::new(
                "a discovered provider registers its client dynamically",
            ));
        }
    };
    if let Ok(client_id) = std::env::var(id_variable)
        && !client_id.is_empty()
    {
        let client_secret = std::env::var(secret_variable)
            .ok()
            .filter(|secret| !secret.is_empty());
        return Ok(Registration {
            client_id,
            client_secret,
        });
    }
    let path = registration_path(file_name);
    if let Some(path) = &path
        && let Ok(bytes) = std::fs::read(path)
    {
        let registration: Registration = serde_json::from_slice(&bytes)
            .map_err(|error| OAuthError::new(format!("{}: {error}", path.display())))?;
        return Ok(registration);
    }
    let bundled = match provider {
        OAuthProvider::Google => BUNDLED_GOOGLE_CLIENT,
        OAuthProvider::Mcp => None,
    };
    if let Some((client_id, client_secret)) = bundled {
        return Ok(Registration {
            client_id: client_id.to_owned(),
            client_secret: client_secret.map(str::to_owned),
        });
    }
    let location = path
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| format!("~/.ansi/oauth/{file_name}"));
    Err(OAuthError::new(format!(
        "this build of ansi ships no OAuth client for {}; set {id_variable} and {secret_variable}, or write {location} with client_id and client_secret",
        match provider {
            OAuthProvider::Google => "Google",
            OAuthProvider::Mcp => "this server",
        }
    )))
}

fn registration_path(file_name: &str) -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    if home.is_empty() {
        return None;
    }
    Some(
        PathBuf::from(home)
            .join(".ansi")
            .join("oauth")
            .join(file_name),
    )
}

/// Runs the authorization code flow with PKCE.
///
/// A loopback listener takes the redirect. `open_browser` is given the
/// authorization URL and returns whether it opened; when it did not, the
/// URL is printed to `prompt` for the person to open. Offline access is
/// requested so a refresh token comes back.
///
/// # Errors
///
/// Returns [`OAuthError`] when the listener cannot bind, the redirect does
/// not arrive in time, the state does not match, the provider reports an
/// error, or the exchange fails.
pub fn authorize(
    endpoints: &Endpoints,
    registration: &Registration,
    scopes: &[String],
    open_browser: &dyn Fn(&str) -> bool,
    prompt: &mut dyn Write,
) -> Result<Authorized, OAuthError> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .map_err(|error| OAuthError::new(format!("cannot listen for the redirect: {error}")))?;
    let port = listener
        .local_addr()
        .map_err(|error| OAuthError::new(error.to_string()))?
        .port();
    let redirect_uri = format!("http://127.0.0.1:{port}/callback");
    let verifier = random_token();
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(ring::digest::digest(
        &ring::digest::SHA256,
        verifier.as_bytes(),
    ));
    let state = random_token();
    let url = format!(
        "{}?{}",
        endpoints.authorize_url,
        form_encode(&[
            ("client_id", registration.client_id.as_str()),
            ("redirect_uri", redirect_uri.as_str()),
            ("response_type", "code"),
            ("scope", scopes.join(" ").as_str()),
            ("code_challenge", challenge.as_str()),
            ("code_challenge_method", "S256"),
            ("state", state.as_str()),
            ("access_type", "offline"),
            ("prompt", "consent"),
        ])
    );
    if open_browser(&url) {
        let _written = writeln!(prompt, "Opening your browser to authorize…");
    } else {
        let _written = writeln!(prompt, "Open this URL in your browser to authorize:\n{url}");
    }
    let _written = prompt.flush();
    let code = wait_for_code(&listener, &state)?;
    let fields = vec![
        ("code", code.as_str()),
        ("client_id", registration.client_id.as_str()),
        ("redirect_uri", redirect_uri.as_str()),
        ("grant_type", "authorization_code"),
        ("code_verifier", verifier.as_str()),
    ];
    let body = with_secret(fields, registration);
    token_request(&endpoints.token_url, &body, None)
}

/// Exchanges a refresh token for a new bearer.
///
/// # Errors
///
/// Returns [`OAuthError`] when the provider refuses or cannot be reached.
pub fn refresh(
    token_url: &str,
    registration: &Registration,
    refresh_token: &str,
) -> Result<Authorized, OAuthError> {
    let fields = vec![
        ("refresh_token", refresh_token),
        ("client_id", registration.client_id.as_str()),
        ("grant_type", "refresh_token"),
    ];
    let body = with_secret(fields, registration);
    token_request(token_url, &body, Some(refresh_token))
}

/// Names the account behind a bearer.
///
/// # Errors
///
/// Returns [`OAuthError`] when the identity call fails or lacks the field.
pub fn identity(endpoints: &Endpoints, access_token: &str) -> Result<String, OAuthError> {
    let agent = agent();
    let mut response = agent
        .get(&endpoints.identity_url)
        .header("Authorization", format!("Bearer {access_token}"))
        .header("Accept", "application/json")
        .call()
        .map_err(|error| OAuthError::new(format!("the identity request failed: {error}")))?;
    let status = response.status().as_u16();
    let body = read_body(&mut response)?;
    if !(200..300).contains(&status) {
        return Err(OAuthError::new(format!(
            "the identity request returned {status}: {}",
            body.trim()
        )));
    }
    let value: Value = serde_json::from_str(&body)
        .map_err(|error| OAuthError::new(format!("the identity response is not JSON: {error}")))?;
    let Some(Value::String(account)) = value.get(&endpoints.identity_field) else {
        return Err(OAuthError::new(format!(
            "the identity response has no {} field",
            endpoints.identity_field
        )));
    };
    Ok(account.clone())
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

/// Returns now as seconds since the Unix epoch.
pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn random_token() -> String {
    let mut bytes = Vec::with_capacity(32);
    bytes.extend_from_slice(Uuid::new_v4().as_bytes());
    bytes.extend_from_slice(Uuid::new_v4().as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

pub(crate) fn wait_for_code(listener: &TcpListener, state: &str) -> Result<String, OAuthError> {
    listener
        .set_nonblocking(false)
        .map_err(|error| OAuthError::new(error.to_string()))?;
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
        match handle_redirect(stream, state) {
            Ok(Some(code)) => return Ok(code),
            Ok(None) => continue,
            Err(error) => return Err(error),
        }
    }
}

fn handle_redirect(mut stream: TcpStream, state: &str) -> Result<Option<String>, OAuthError> {
    let mut reader = BufReader::new(
        stream
            .try_clone()
            .map_err(|error| OAuthError::new(error.to_string()))?,
    );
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
    if path != "/callback" {
        respond(&mut stream, 404, "Not the redirect.");
        return Ok(None);
    }
    let parameters = parse_query(query);
    let mut code = None;
    let mut received_state = None;
    let mut error = None;
    for (key, value) in parameters {
        match key.as_str() {
            "code" => code = Some(value),
            "state" => received_state = Some(value),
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
    Ok(Some(code))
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

fn token_request(
    token_url: &str,
    body: &str,
    refresh_token: Option<&str>,
) -> Result<Authorized, OAuthError> {
    let agent = agent();
    let mut response = agent
        .post(token_url)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("Accept", "application/json")
        .send(body)
        .map_err(|error| OAuthError::new(format!("the token request failed: {error}")))?;
    let status = response.status().as_u16();
    let text = read_body(&mut response)?;
    let value: Value = serde_json::from_str(&text)
        .map_err(|error| OAuthError::new(format!("the token response is not JSON: {error}")))?;
    if !(200..300).contains(&status) {
        let detail = value
            .get("error_description")
            .or_else(|| value.get("error"))
            .and_then(Value::as_str)
            .unwrap_or("no detail");
        return Err(OAuthError::new(format!(
            "the token endpoint returned {status}: {detail}"
        )));
    }
    let Some(access_token) = value.get("access_token").and_then(Value::as_str) else {
        return Err(OAuthError::new("the token response has no access_token"));
    };
    let refresh_token = value
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| refresh_token.map(str::to_owned));
    let expires_at = value
        .get("expires_in")
        .and_then(Value::as_u64)
        .map(|seconds| unix_now() + seconds);
    let mut scopes = Vec::new();
    if let Some(granted) = value.get("scope").and_then(Value::as_str) {
        for scope in granted.split_whitespace() {
            scopes.push(scope.to_owned());
        }
    }
    Ok(Authorized {
        access_token: access_token.to_owned(),
        refresh_token,
        expires_at,
        scopes,
    })
}

/// Adds the client secret to a token request only when the client has one:
/// a public client sends none, and an empty one is refused by strict servers.
fn with_secret<'a>(mut fields: Vec<(&'a str, &'a str)>, registration: &'a Registration) -> String {
    if let Some(secret) = &registration.client_secret {
        fields.push(("client_secret", secret.as_str()));
    }
    form_encode(&fields)
}

fn agent() -> ureq::Agent {
    let config = ureq::config::Config::builder()
        .timeout_global(Some(HTTP_TIMEOUT))
        .http_status_as_error(false)
        .build();
    ureq::Agent::new_with_config(config)
}

fn read_body(response: &mut ureq::http::Response<ureq::Body>) -> Result<String, OAuthError> {
    let mut text = String::new();
    response
        .body_mut()
        .with_config()
        .limit(MAX_BODY_BYTES)
        .reader()
        .read_to_string(&mut text)
        .map_err(|error| OAuthError::new(format!("the response could not be read: {error}")))?;
    Ok(text)
}

/// Encodes pairs as `application/x-www-form-urlencoded`.
pub fn form_encode(pairs: &[(&str, &str)]) -> String {
    let mut output = String::new();
    for (key, value) in pairs {
        if !output.is_empty() {
            output.push('&');
        }
        output.push_str(&percent_encode(key));
        output.push('=');
        output.push_str(&percent_encode(value));
    }
    output
}

fn percent_encode(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    for byte in text.bytes() {
        let plain = byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte);
        if plain {
            output.push(byte as char);
        } else {
            output.push_str(&format!("%{byte:02X}"));
        }
    }
    output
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
