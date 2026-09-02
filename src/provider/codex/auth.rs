//! Loads, caches, and refreshes the Codex CLI login used by the Codex adapter.
//!
//! The login lives in the Codex CLI's `auth.json`, which other Codex
//! processes may rewrite at any time. Reads and refreshes therefore happen
//! under the CLI's lock file and rewrite the document atomically, but they
//! happen rarely: the parsed tokens are cached with their expiry so a
//! generation normally touches no file at all.

use std::env;
use std::error::Error;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use fs2::FileExt as _;
use serde::Deserialize;

use crate::capability::CancellationToken;
use crate::provider::model::{ModelConfigError, ModelError};
use crate::provider::transport;

const OAUTH_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
const OAUTH_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const REFRESH_TIMEOUT: Duration = Duration::from_secs(30);
const REFRESH_RESPONSE_LIMIT: u64 = 1_048_576;
const EXPIRY_MARGIN_SECONDS: u64 = 300;

/// Reports failures while locating or refreshing a Codex CLI login.
#[derive(Debug)]
pub enum CodexAuthError {
    /// Reports invalid Responses configuration.
    Configuration(ModelConfigError),
    /// Reports that no Codex home directory is available.
    MissingHome,
    /// Reports an unavailable Codex CLI login file.
    MissingLogin {
        /// Stores the credential path that was not found.
        path: PathBuf,
    },
    /// Reports an unreadable or malformed login file.
    InvalidLogin {
        /// Stores the credential path that could not be used.
        path: PathBuf,
        /// Stores bounded filesystem or decoding diagnostics.
        message: String,
    },
    /// Reports a failed OAuth refresh.
    Refresh {
        /// Stores bounded OAuth diagnostics.
        message: String,
    },
    /// Reports that the caller cancelled before an expired login was refreshed.
    Cancelled,
}

impl fmt::Display for CodexAuthError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Configuration(error) => error.fmt(formatter),
            Self::MissingHome => formatter.write_str(
                "could not locate Codex credentials because neither CODEX_HOME nor HOME is set",
            ),
            Self::MissingLogin { path } => write!(
                formatter,
                "Codex login not found at {}; run `codex login` with ChatGPT first",
                path.display()
            ),
            Self::InvalidLogin { path, message } => {
                write!(
                    formatter,
                    "invalid Codex login at {}: {message}",
                    path.display()
                )
            }
            Self::Refresh { message } => {
                write!(formatter, "could not refresh Codex login: {message}")
            }
            Self::Cancelled => formatter.write_str("Codex login refresh was cancelled"),
        }
    }
}

impl Error for CodexAuthError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Configuration(error) => Some(error),
            Self::MissingHome
            | Self::MissingLogin { path: _ }
            | Self::InvalidLogin {
                path: _,
                message: _,
            }
            | Self::Refresh { message: _ }
            | Self::Cancelled => None,
        }
    }
}

/// Holds a ChatGPT access token without exposing it through `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct AccessToken(String);

impl AccessToken {
    pub(super) fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for AccessToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("AccessToken([REDACTED])")
    }
}

/// Carries the two values every Codex request must present.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CodexCredentials {
    pub(super) access_token: AccessToken,
    pub(super) account_id: String,
}

#[derive(Debug)]
struct CachedLogin {
    credentials: CodexCredentials,
    expires_at: Option<u64>,
}

/// Serves Codex credentials from memory, touching the login file only when
/// nothing is cached, the cached token is about to expire, or a rejection
/// invalidated it.
#[derive(Debug)]
pub(super) struct CredentialStore {
    path: PathBuf,
    token_url: String,
    agent: ureq::Agent,
    cached: Option<CachedLogin>,
}

impl CredentialStore {
    pub(super) fn new(path: PathBuf) -> Self {
        Self {
            path,
            token_url: OAUTH_TOKEN_URL.to_owned(),
            agent: transport::http_agent(REFRESH_TIMEOUT),
            cached: None,
        }
    }

    /// Returns credentials valid for at least the expiry margin.
    ///
    /// # Errors
    ///
    /// Returns an error when the login file is missing or malformed, when an
    /// expiring token cannot be refreshed, or when `cancellation` fires before
    /// a refresh request is sent.
    pub(super) fn credentials(
        &mut self,
        cancellation: &CancellationToken,
    ) -> Result<CodexCredentials, CodexAuthError> {
        if let Some(cached) = &self.cached
            && !is_expiring(cached.expires_at)
        {
            return Ok(cached.credentials.clone());
        }
        let cached = self.load(cancellation)?;
        let credentials = cached.credentials.clone();
        self.cached = Some(cached);
        Ok(credentials)
    }

    /// Forgets the cached login after the provider rejected it, so the next
    /// request re-reads a file another Codex process may have refreshed.
    pub(super) fn invalidate(&mut self) {
        self.cached = None;
    }

    fn load(&self, cancellation: &CancellationToken) -> Result<CachedLogin, CodexAuthError> {
        if !self.path.exists() {
            return Err(CodexAuthError::MissingLogin {
                path: self.path.clone(),
            });
        }
        let mut lock_path = self.path.as_os_str().to_os_string();
        lock_path.push(".lock");
        let lock_path = PathBuf::from(lock_path);
        let lock = open_lock(&lock_path)?;
        lock.lock_exclusive()
            .map_err(|error| invalid_login(&self.path, error))?;
        let result = self.load_locked(cancellation);
        fs2::FileExt::unlock(&lock).map_err(|error| invalid_login(&self.path, error))?;
        result
    }

    fn load_locked(&self, cancellation: &CancellationToken) -> Result<CachedLogin, CodexAuthError> {
        let mut document = read_auth_document(&self.path)?;
        let tokens = read_tokens(&self.path, &document)?;
        let tokens = if is_expiring(token_expiry(&tokens.access_token)) {
            let mut refreshed = self.refresh(&tokens.refresh_token, cancellation)?;
            if refreshed.id_token.is_none() {
                refreshed.id_token.clone_from(&tokens.id_token);
            }
            refreshed.account_id = account_id(&tokens);
            update_auth_document(&mut document, &tokens, &refreshed)?;
            write_auth_document(&self.path, &document)?;
            refreshed
        } else {
            tokens
        };
        let account_id = account_id(&tokens).ok_or_else(|| CodexAuthError::InvalidLogin {
            path: self.path.clone(),
            message: String::from("login does not contain a ChatGPT account identifier"),
        })?;
        Ok(CachedLogin {
            expires_at: token_expiry(&tokens.access_token),
            credentials: CodexCredentials {
                access_token: AccessToken(tokens.access_token),
                account_id,
            },
        })
    }

    /// Exchanges the refresh token for a new access token.
    ///
    /// Cancellation is honored only before the request goes out: the OAuth
    /// server rotates the refresh token, so abandoning a completed exchange
    /// before it is persisted would strand the login.
    fn refresh(
        &self,
        refresh_token: &str,
        cancellation: &CancellationToken,
    ) -> Result<AuthTokens, CodexAuthError> {
        if refresh_token.trim().is_empty() {
            return Err(CodexAuthError::Refresh {
                message: String::from("login has no refresh token; run `codex login` again"),
            });
        }
        if cancellation.is_cancelled() {
            return Err(CodexAuthError::Cancelled);
        }
        let body = serde_json::json!({
            "client_id": OAUTH_CLIENT_ID,
            "grant_type": "refresh_token",
            "refresh_token": refresh_token,
        });
        let response = transport::post_json(
            &self.agent,
            &self.token_url,
            &[],
            &body,
            REFRESH_RESPONSE_LIMIT,
        )
        .map_err(refresh_error)?;
        let document = response.read_json().map_err(refresh_error)?;
        let response: RefreshResponse =
            serde_json::from_value(document).map_err(|error| CodexAuthError::Refresh {
                message: format!("malformed OAuth response: {error}"),
            })?;
        if response.access_token.trim().is_empty() {
            return Err(CodexAuthError::Refresh {
                message: String::from("OAuth response did not contain an access token"),
            });
        }
        Ok(AuthTokens {
            access_token: response.access_token,
            refresh_token: response
                .refresh_token
                .unwrap_or_else(|| refresh_token.to_owned()),
            id_token: response.id_token,
            account_id: None,
        })
    }
}

struct AuthTokens {
    access_token: String,
    refresh_token: String,
    id_token: Option<String>,
    account_id: Option<String>,
}

#[derive(Deserialize)]
struct RefreshResponse {
    access_token: String,
    refresh_token: Option<String>,
    id_token: Option<String>,
}

fn refresh_error(error: ModelError) -> CodexAuthError {
    match error {
        ModelError::Cancelled => CodexAuthError::Cancelled,
        ModelError::HttpStatus {
            status,
            request_id: _,
            message,
        } => CodexAuthError::Refresh {
            message: format!("OAuth endpoint returned HTTP {status}: {message}"),
        },
        ModelError::ResponseTooLarge { limit } => CodexAuthError::Refresh {
            message: format!("OAuth response exceeded {limit} bytes"),
        },
        ModelError::Transport { message }
        | ModelError::MalformedResponse { message }
        | ModelError::InvalidResponse { message }
        | ModelError::Configuration { message }
        | ModelError::NonCanonicalDocument { message } => CodexAuthError::Refresh { message },
    }
}

fn is_expiring(expires_at: Option<u64>) -> bool {
    let Some(expires_at) = expires_at else {
        return false;
    };
    expires_at <= unix_timestamp().saturating_add(EXPIRY_MARGIN_SECONDS)
}

fn read_auth_document(path: &Path) -> Result<serde_json::Value, CodexAuthError> {
    let body = fs::read_to_string(path).map_err(|error| match error.kind() {
        io::ErrorKind::NotFound => CodexAuthError::MissingLogin {
            path: path.to_path_buf(),
        },
        _other => invalid_login(path, error),
    })?;
    serde_json::from_str(&body).map_err(|error| invalid_login(path, error))
}

fn read_tokens(path: &Path, document: &serde_json::Value) -> Result<AuthTokens, CodexAuthError> {
    let Some(tokens) = document
        .get("tokens")
        .and_then(serde_json::Value::as_object)
    else {
        return Err(CodexAuthError::InvalidLogin {
            path: path.to_path_buf(),
            message: String::from("missing tokens object; run `codex login` with ChatGPT"),
        });
    };
    let access_token =
        token_field(tokens, "access_token").ok_or_else(|| CodexAuthError::InvalidLogin {
            path: path.to_path_buf(),
            message: String::from("missing access token; run `codex login` with ChatGPT"),
        })?;
    Ok(AuthTokens {
        access_token,
        refresh_token: token_field(tokens, "refresh_token").unwrap_or_default(),
        id_token: token_field(tokens, "id_token"),
        account_id: token_field(tokens, "account_id"),
    })
}

fn token_field(tokens: &serde_json::Map<String, serde_json::Value>, name: &str) -> Option<String> {
    tokens
        .get(name)
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned)
}

fn update_auth_document(
    document: &mut serde_json::Value,
    previous: &AuthTokens,
    refreshed: &AuthTokens,
) -> Result<(), CodexAuthError> {
    let Some(tokens) = document
        .get_mut("tokens")
        .and_then(serde_json::Value::as_object_mut)
    else {
        return Err(CodexAuthError::Refresh {
            message: String::from("login tokens disappeared during refresh"),
        });
    };
    tokens.insert(
        String::from("access_token"),
        serde_json::Value::String(refreshed.access_token.clone()),
    );
    tokens.insert(
        String::from("refresh_token"),
        serde_json::Value::String(refreshed.refresh_token.clone()),
    );
    let id_token = refreshed.id_token.as_ref().or(previous.id_token.as_ref());
    if let Some(id_token) = id_token {
        tokens.insert(
            String::from("id_token"),
            serde_json::Value::String(id_token.clone()),
        );
    }
    let account_id = account_id(refreshed).or_else(|| account_id(previous));
    if let Some(account_id) = account_id {
        tokens.insert(
            String::from("account_id"),
            serde_json::Value::String(account_id),
        );
    }
    let refreshed_at = chrono::Utc::now().to_rfc3339();
    let Some(document) = document.as_object_mut() else {
        return Err(CodexAuthError::Refresh {
            message: String::from("login document root changed during refresh"),
        });
    };
    document.insert(
        String::from("last_refresh"),
        serde_json::Value::String(refreshed_at),
    );
    Ok(())
}

fn write_auth_document(path: &Path, document: &serde_json::Value) -> Result<(), CodexAuthError> {
    let parent = path.parent().ok_or_else(|| CodexAuthError::InvalidLogin {
        path: path.to_path_buf(),
        message: String::from("credential path has no parent directory"),
    })?;
    let mut temporary =
        tempfile::NamedTempFile::new_in(parent).map_err(|error| invalid_login(path, error))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        temporary
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|error| invalid_login(path, error))?;
    }
    serde_json::to_writer_pretty(&mut temporary, document)
        .map_err(|error| invalid_login(path, error))?;
    temporary
        .write_all(b"\n")
        .map_err(|error| invalid_login(path, error))?;
    temporary
        .as_file()
        .sync_all()
        .map_err(|error| invalid_login(path, error))?;
    temporary
        .persist(path)
        .map_err(|error| invalid_login(path, error.error))?;
    Ok(())
}

fn open_lock(path: &Path) -> Result<File, CodexAuthError> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .map_err(|error| invalid_login(path, error))
}

fn invalid_login(path: &Path, error: impl fmt::Display) -> CodexAuthError {
    CodexAuthError::InvalidLogin {
        path: path.to_path_buf(),
        message: error.to_string(),
    }
}

fn account_id(tokens: &AuthTokens) -> Option<String> {
    tokens
        .account_id
        .clone()
        .or_else(|| tokens.id_token.as_deref().and_then(jwt_account_id))
        .or_else(|| jwt_account_id(&tokens.access_token))
}

fn jwt_account_id(token: &str) -> Option<String> {
    let payload = jwt_payload(token)?;
    payload
        .get("https://api.openai.com/auth")
        .and_then(|claim| claim.get("chatgpt_account_id"))
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned)
}

fn token_expiry(token: &str) -> Option<u64> {
    jwt_payload(token)?.get("exp")?.as_u64()
}

fn jwt_payload(token: &str) -> Option<serde_json::Value> {
    let payload = token.split('.').nth(1)?;
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .ok()?;
    serde_json::from_slice(&decoded).ok()
}

/// Resolves the Codex CLI login file from `CODEX_HOME` or the home directory.
///
/// # Errors
///
/// Returns [`CodexAuthError::MissingHome`] when neither variable is set.
pub(super) fn default_auth_path() -> Result<PathBuf, CodexAuthError> {
    if let Some(home) = env::var_os("CODEX_HOME") {
        return Ok(PathBuf::from(home).join("auth.json"));
    }
    let Some(home) = env::var_os("HOME") else {
        return Err(CodexAuthError::MissingHome);
    };
    Ok(PathBuf::from(home).join(".codex").join("auth.json"))
}

pub(super) fn unix_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
pub(super) mod testing {
    use std::path::Path;

    use base64::Engine as _;

    /// Builds an unsigned JWT carrying an expiry and a ChatGPT account claim.
    pub(crate) fn access_token(expires_at: u64, account_id: &str) -> String {
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
            serde_json::json!({
                "exp": expires_at,
                "https://api.openai.com/auth": {
                    "chatgpt_account_id": account_id
                }
            })
            .to_string(),
        );
        format!("header.{payload}.signature")
    }

    /// Writes a minimal Codex CLI login file.
    pub(crate) fn write_login(path: &Path, access_token: &str, refresh_token: &str) {
        std::fs::write(
            path,
            serde_json::json!({
                "tokens": {
                    "access_token": access_token,
                    "refresh_token": refresh_token
                }
            })
            .to_string(),
        )
        .unwrap();
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::thread;

    use super::testing::{access_token, write_login};
    use super::*;
    use crate::provider::transport::testing::read_http_request;

    #[test]
    fn auth_document_reads_account_claim_without_exposing_token() {
        let tokens = AuthTokens {
            access_token: access_token(unix_timestamp() + 3_600, "account-123"),
            refresh_token: String::from("refresh-secret"),
            id_token: None,
            account_id: None,
        };

        assert_eq!(account_id(&tokens).as_deref(), Some("account-123"));
        assert!(format!("{:?}", AccessToken(tokens.access_token)).contains("[REDACTED]"));
    }

    #[test]
    fn cached_login_is_reused_until_invalidated() {
        let directory = tempfile::tempdir().unwrap();
        let auth_path = directory.path().join("auth.json");
        let first = access_token(unix_timestamp() + 3_600, "account-123");
        write_login(&auth_path, &first, "refresh-secret");
        let mut store = CredentialStore::new(auth_path.clone());
        let cancellation = CancellationToken::new();

        let loaded = store.credentials(&cancellation).unwrap();
        let second = access_token(unix_timestamp() + 7_200, "account-123");
        write_login(&auth_path, &second, "refresh-secret");
        let cached = store.credentials(&cancellation).unwrap();
        store.invalidate();
        let reloaded = store.credentials(&cancellation).unwrap();

        assert_eq!(loaded.access_token.as_str(), first);
        assert_eq!(cached, loaded);
        assert_eq!(reloaded.access_token.as_str(), second);
    }

    #[test]
    fn expiring_login_without_refresh_token_is_rejected() {
        let directory = tempfile::tempdir().unwrap();
        let auth_path = directory.path().join("auth.json");
        let expiring = access_token(unix_timestamp() + EXPIRY_MARGIN_SECONDS / 2, "account-123");
        write_login(&auth_path, &expiring, "");
        let mut store = CredentialStore::new(auth_path.clone());
        store.token_url = String::from("http://127.0.0.1:1");
        let cancellation = CancellationToken::new();

        let error = store.credentials(&cancellation).unwrap_err();

        let CodexAuthError::Refresh { message } = error else {
            panic!("an expiring token without a refresh token must fail: {error:?}");
        };
        assert!(message.contains("no refresh token"), "{message}");
    }

    #[test]
    fn cancelled_refresh_never_contacts_the_oauth_endpoint() {
        let directory = tempfile::tempdir().unwrap();
        let auth_path = directory.path().join("auth.json");
        write_login(&auth_path, &access_token(1, "account-123"), "old-refresh");
        let mut store = CredentialStore::new(auth_path);
        store.token_url = String::from("http://127.0.0.1:1");
        let cancellation = CancellationToken::new();
        cancellation.cancel();

        let error = store.credentials(&cancellation).unwrap_err();

        let CodexAuthError::Cancelled = error else {
            panic!("a cancelled refresh must report cancellation: {error:?}");
        };
    }

    #[test]
    fn expired_login_is_refreshed_and_rewritten_atomically() {
        let directory = tempfile::tempdir().unwrap();
        let auth_path = directory.path().join("auth.json");
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::json!({"exp": 1}).to_string());
        fs::write(
            &auth_path,
            serde_json::json!({
                "tokens": {
                    "access_token": format!("header.{payload}.signature"),
                    "refresh_token": "old-refresh",
                    "account_id": "account-123"
                },
                "unrelated": "preserved"
            })
            .to_string(),
        )
        .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let token_url = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut stream, _address) = listener.accept().unwrap();
            let request = read_http_request(&mut stream);
            let body = serde_json::json!({
                "access_token": "new-access",
                "refresh_token": "new-refresh"
            })
            .to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
            request
        });
        let mut store = CredentialStore::new(auth_path.clone());
        store.token_url = token_url;

        let credentials = store.credentials(&CancellationToken::new()).unwrap();
        let request = server.join().unwrap();
        let request_body = request.split_once("\r\n\r\n").unwrap().1;
        let request_body: serde_json::Value = serde_json::from_str(request_body).unwrap();
        let rewritten: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(auth_path).unwrap()).unwrap();

        assert_eq!(credentials.access_token.as_str(), "new-access");
        assert_eq!(credentials.account_id, "account-123");
        assert_eq!(request_body["refresh_token"], "old-refresh");
        assert_eq!(rewritten["tokens"]["access_token"], "new-access");
        assert_eq!(rewritten["tokens"]["refresh_token"], "new-refresh");
        assert_eq!(rewritten["unrelated"], "preserved");
        assert!(rewritten["last_refresh"].is_string());
    }

    #[test]
    fn refresh_failures_name_the_oauth_status() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let token_url = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut stream, _address) = listener.accept().unwrap();
            let _request = read_http_request(&mut stream);
            let body = r#"{"error":{"message":"refresh token revoked"}}"#;
            let response = format!(
                "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
        });
        let mut store = CredentialStore::new(PathBuf::from("unused"));
        store.token_url = token_url;

        let result = store.refresh("old-refresh", &CancellationToken::new());

        server.join().unwrap();
        let Err(CodexAuthError::Refresh { message }) = result else {
            panic!("a rejected refresh must be a refresh error");
        };
        assert_eq!(
            message,
            "OAuth endpoint returned HTTP 401: refresh token revoked"
        );
    }
}
