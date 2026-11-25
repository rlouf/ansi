//! Loads, caches, and refreshes the Codex CLI login used for Codex requests.
//!
//! The login lives in the Codex CLI's `auth.json`, which other Codex
//! processes may rewrite at any time. Reads and refreshes therefore happen
//! under the CLI's lock file and rewrite the document atomically, but they
//! happen rarely: parsed tokens are cached with their expiry so a run
//! normally touches no file at all.

use std::collections::BTreeMap;
use std::env;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ansi_agent::CodexCredentials;
use base64::Engine as _;
use serde::Deserialize;

use crate::host::io_runtime::io_runtime;

const OAUTH_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
const OAUTH_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const REFRESH_TIMEOUT: Duration = Duration::from_secs(30);
const REFRESH_RESPONSE_LIMIT: u64 = 1_048_576;
const EXPIRY_MARGIN_SECONDS: u64 = 300;

/// Reports failures while locating or refreshing a Codex CLI login.
#[derive(Debug)]
pub enum CodexAuthError {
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
}

impl fmt::Display for CodexAuthError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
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
        }
    }
}

impl std::error::Error for CodexAuthError {}

#[derive(Clone)]
struct CachedLogin {
    credentials: CodexCredentials,
    expires_at: Option<u64>,
}

/// Serves Codex credentials from memory, touching the login file only when
/// nothing is cached or the cached token is about to expire.
pub struct CredentialStore {
    path: PathBuf,
    token_url: String,
    cached: Option<CachedLogin>,
}

impl CredentialStore {
    /// Creates a store over one Codex CLI login file.
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            token_url: OAUTH_TOKEN_URL.to_owned(),
            cached: None,
        }
    }

    /// Returns credentials valid for at least the expiry margin.
    ///
    /// # Errors
    ///
    /// Returns [`CodexAuthError`] when the login file is missing or malformed
    /// or when an expiring token cannot be refreshed.
    pub fn credentials(&mut self) -> Result<CodexCredentials, CodexAuthError> {
        if let Some(cached) = &self.cached
            && !is_expiring(cached.expires_at)
        {
            return Ok(cached.credentials.clone());
        }
        let cached = self.load()?;
        let credentials = cached.credentials.clone();
        self.cached = Some(cached);
        Ok(credentials)
    }

    /// Forgets the cached login after the provider rejected it, so the next
    /// request re-reads a file another Codex process may have refreshed.
    pub fn invalidate(&mut self) {
        self.cached = None;
    }

    fn load(&self) -> Result<CachedLogin, CodexAuthError> {
        if !self.path.exists() {
            return Err(CodexAuthError::MissingLogin {
                path: self.path.clone(),
            });
        }
        let mut lock_path = self.path.as_os_str().to_os_string();
        lock_path.push(".lock");
        let lock = open_lock(Path::new(&lock_path))?;
        lock.lock()
            .map_err(|error| invalid_login(&self.path, error))?;
        let result = self.load_locked();
        lock.unlock()
            .map_err(|error| invalid_login(&self.path, error))?;
        result
    }

    fn load_locked(&self) -> Result<CachedLogin, CodexAuthError> {
        let mut document = read_auth_document(&self.path)?;
        let tokens = read_tokens(&self.path, &document)?;
        let tokens = if is_expiring(token_expiry(&tokens.access_token)) {
            let mut refreshed = self.refresh(&tokens.refresh_token)?;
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
            credentials: CodexCredentials::new(tokens.access_token, account_id),
        })
    }

    /// Exchanges the refresh token for a new access token.
    ///
    /// The OAuth server rotates the refresh token, so the exchange is never
    /// abandoned once sent: a completed exchange that is not persisted would
    /// strand the login.
    fn refresh(&self, refresh_token: &str) -> Result<AuthTokens, CodexAuthError> {
        if refresh_token.trim().is_empty() {
            return Err(CodexAuthError::Refresh {
                message: String::from("login has no refresh token; run `codex login` again"),
            });
        }
        let body = serde_json::json!({
            "client_id": OAUTH_CLIENT_ID,
            "grant_type": "refresh_token",
            "refresh_token": refresh_token,
        });
        let (status, document) = post_refresh_json(&self.token_url, &body)?;
        if !(200..300).contains(&status) {
            let message = document
                .get("error")
                .and_then(|error| error.get("message"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("no error message")
                .to_owned();
            return Err(CodexAuthError::Refresh {
                message: format!("OAuth endpoint returned HTTP {status}: {message}"),
            });
        }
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

fn post_refresh_json(
    url: &str,
    body: &serde_json::Value,
) -> Result<(u16, serde_json::Value), CodexAuthError> {
    let url = url.to_owned();
    let body = body.clone();
    let run = move || -> Result<(u16, serde_json::Value), CodexAuthError> {
        let runtime = io_runtime().map_err(|error| CodexAuthError::Refresh {
            message: error.to_string(),
        })?;
        runtime.block_on(async move {
            let client = reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(REFRESH_TIMEOUT)
                .timeout(REFRESH_TIMEOUT)
                .build()
                .map_err(|error| CodexAuthError::Refresh {
                    message: error.to_string(),
                })?;
            let mut response = client
                .post(&url)
                .json(&body)
                .send()
                .await
                .map_err(|error| CodexAuthError::Refresh {
                    message: error.to_string(),
                })?;
            let status = response.status().as_u16();
            let mut bytes = Vec::new();
            while let Some(chunk) =
                response
                    .chunk()
                    .await
                    .map_err(|error| CodexAuthError::Refresh {
                        message: error.to_string(),
                    })?
            {
                let next_len = bytes.len().saturating_add(chunk.len()) as u64;
                if next_len > REFRESH_RESPONSE_LIMIT {
                    return Err(CodexAuthError::Refresh {
                        message: format!(
                            "OAuth response exceeded {REFRESH_RESPONSE_LIMIT} byte limit"
                        ),
                    });
                }
                bytes.extend_from_slice(&chunk);
            }
            let document = serde_json::from_slice(&bytes).unwrap_or_else(|_| {
                serde_json::Value::String(String::from_utf8_lossy(&bytes).trim().to_owned())
            });
            Ok((status, document))
        })
    };
    if tokio::runtime::Handle::try_current().is_ok() {
        std::thread::scope(|scope| {
            scope.spawn(run).join().unwrap_or_else(|_| {
                Err(CodexAuthError::Refresh {
                    message: String::from("OAuth refresh worker panicked"),
                })
            })
        })
    } else {
        run()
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

/// Returns credentials for the Codex CLI login, refreshing them when needed.
///
/// Stores are kept per login path for the life of the process, so repeated
/// runs reuse a parsed token until it nears expiry.
///
/// # Errors
///
/// Returns [`CodexAuthError`] when the login cannot be located, read, or
/// refreshed.
pub fn codex_credentials() -> Result<CodexCredentials, CodexAuthError> {
    static STORES: OnceLock<Mutex<BTreeMap<PathBuf, CredentialStore>>> = OnceLock::new();
    let path = default_auth_path()?;
    let mut stores = STORES
        .get_or_init(|| Mutex::new(BTreeMap::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let store = stores
        .entry(path.clone())
        .or_insert_with(|| CredentialStore::new(path));
    store.credentials()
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
pub fn default_auth_path() -> Result<PathBuf, CodexAuthError> {
    if let Some(home) = env::var_os("CODEX_HOME") {
        return Ok(PathBuf::from(home).join("auth.json"));
    }
    let Some(home) = env::var_os("HOME") else {
        return Err(CodexAuthError::MissingHome);
    };
    Ok(PathBuf::from(home).join(".codex").join("auth.json"))
}

fn unix_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests;
