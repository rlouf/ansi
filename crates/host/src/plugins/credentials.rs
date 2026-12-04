//! Where connected accounts and their tokens are kept.
//!
//! One file per provider and account under `~/.ansi/credentials/`, readable
//! by its owner only. The file is the store behind rmcp's authorization
//! manager, which loads, refreshes, and saves tokens through it; the file
//! lock is the manager's refresh guard, so a REPL and a server refreshing
//! the same rotating token never both exchange it.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use ansi_plugin::{ErrorCode, OAuthProvider, PluginError, PluginManifest};
use async_trait::async_trait;
use rmcp::transport::auth::{
    AuthError, AuthorizationManager, CredentialRefreshGuard, CredentialStore as RmcpStore,
    OAuthClientConfig, StoredCredentials,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::authorize::{PLACEHOLDER_REDIRECT, Registration, google_metadata};

/// Names the party an account belongs to: `google`, or the host of a server
/// that authorizes on its own.
///
/// # Examples
///
/// ```
/// use ansi_plugin::OAuthProvider;
/// use ansi_host::plugins::ProviderKey;
///
/// assert_eq!(ProviderKey::of(OAuthProvider::Google, "https://x").as_str(), "google");
/// assert_eq!(
///     ProviderKey::of(OAuthProvider::Mcp, "https://mcp.linear.app/mcp").as_str(),
///     "mcp.linear.app"
/// );
/// ```
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ProviderKey(String);

impl ProviderKey {
    /// Derives the key for a plugin's provider and server.
    pub fn of(provider: OAuthProvider, server_url: &str) -> Self {
        match provider {
            OAuthProvider::Google => ProviderKey("google".to_owned()),
            OAuthProvider::Mcp => ProviderKey(host_of(server_url)),
        }
    }

    /// Validates a stored provider key such as `google` or `mcp.linear.app`.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        let normalized = raw.trim().to_ascii_lowercase();
        if normalized.is_empty()
            || normalized == "."
            || normalized == ".."
            || normalized == "webhooks"
            || normalized == "tokens"
            || normalized.starts_with('.')
            || normalized.contains('/')
            || normalized.contains('\\')
        {
            return None;
        }
        Some(ProviderKey(normalized))
    }

    /// Returns the key as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ProviderKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

fn host_of(url: &str) -> String {
    let rest = url.split_once("://").map(|(_, rest)| rest).unwrap_or(url);
    let host = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let host = host.rsplit('@').next().unwrap_or(host);
    host.to_ascii_lowercase()
}

/// One connected account.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredCredential {
    /// The account, as the provider names it.
    pub account: String,
    /// The provider.
    pub provider: OAuthProvider,
    /// The server the authorization was made against.
    pub server: String,
    /// The client the tokens were issued to.
    pub registration: Registration,
    /// The tokens and grants, in rmcp's own shape.
    pub credentials: Value,
}

impl StoredCredential {
    /// Returns the tokens as rmcp reads them.
    ///
    /// # Errors
    ///
    /// Returns the deserialization message when the record is malformed.
    pub fn rmcp_credentials(&self) -> Result<StoredCredentials, String> {
        serde_json::from_value(self.credentials.clone()).map_err(|error| error.to_string())
    }

    /// Returns the scopes the provider granted.
    pub fn granted_scopes(&self) -> Vec<String> {
        let mut scopes = Vec::new();
        if let Some(Value::Array(granted)) = self.credentials.get("granted_scopes") {
            for scope in granted {
                if let Value::String(scope) = scope {
                    scopes.push(scope.clone());
                }
            }
        }
        scopes
    }
}

/// Why a credential could not be read or written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CredentialError {
    path: PathBuf,
    message: String,
}

impl CredentialError {
    fn new(path: &Path, message: impl Into<String>) -> Self {
        CredentialError {
            path: path.to_path_buf(),
            message: message.into(),
        }
    }
}

impl fmt::Display for CredentialError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.path.display(), self.message)
    }
}

impl std::error::Error for CredentialError {}

/// The per-user credential directory.
#[derive(Clone, Debug)]
pub struct CredentialStore {
    root: PathBuf,
}

impl CredentialStore {
    /// Opens the store at a directory.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        CredentialStore { root: root.into() }
    }

    /// Opens the per-user store, `~/.ansi/credentials`.
    pub fn default_location() -> Option<Self> {
        let home = std::env::var_os("HOME")?;
        if home.is_empty() {
            return None;
        }
        Some(CredentialStore::new(
            PathBuf::from(home).join(".ansi").join("credentials"),
        ))
    }

    /// Lists the accounts connected for a provider, sorted.
    ///
    /// # Errors
    ///
    /// Returns [`CredentialError`] when the provider's directory cannot be read.
    pub fn accounts(&self, provider: &ProviderKey) -> Result<Vec<String>, CredentialError> {
        let directory = self.root.join(provider.as_str());
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(CredentialError::new(&directory, error.to_string())),
        };
        let mut accounts = Vec::new();
        for entry in entries {
            let entry =
                entry.map_err(|error| CredentialError::new(&directory, error.to_string()))?;
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let Some(account) = name.strip_suffix(".json") else {
                continue;
            };
            if account.starts_with('.') {
                continue;
            }
            accounts.push(decode_account(account));
        }
        accounts.sort();
        Ok(accounts)
    }

    /// Reads one account's record.
    ///
    /// # Errors
    ///
    /// Returns [`CredentialError`] when the file exists but cannot be read or
    /// parsed.
    pub fn read(
        &self,
        provider: &ProviderKey,
        account: &str,
    ) -> Result<Option<StoredCredential>, CredentialError> {
        read_record(&self.path(provider, account))
    }

    /// Writes one account's record, owner-readable only.
    ///
    /// # Errors
    ///
    /// Returns [`CredentialError`] when the directory or file cannot be
    /// written.
    pub fn write(
        &self,
        provider: &ProviderKey,
        credential: &StoredCredential,
    ) -> Result<(), CredentialError> {
        let path = self.path(provider, &credential.account);
        let Some(directory) = path.parent() else {
            return Err(CredentialError::new(&path, "has no parent directory"));
        };
        fs::create_dir_all(directory)
            .map_err(|error| CredentialError::new(directory, error.to_string()))?;
        fs::set_permissions(&self.root, fs::Permissions::from_mode(0o700))
            .map_err(|error| CredentialError::new(&self.root, error.to_string()))?;
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700))
            .map_err(|error| CredentialError::new(directory, error.to_string()))?;
        write_record(&path, credential)
    }

    /// Removes one account's record and reports whether it existed.
    ///
    /// Clears the provider's default account if it pointed at `account`.
    ///
    /// # Errors
    ///
    /// Returns [`CredentialError`] when the file exists but cannot be removed.
    pub fn remove(&self, provider: &ProviderKey, account: &str) -> Result<bool, CredentialError> {
        let path = self.path(provider, account);
        let lock = lock_path(&path);
        let _removed_lock = fs::remove_file(lock);
        let removed = match fs::remove_file(&path) {
            Ok(()) => true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(CredentialError::new(&path, error.to_string())),
        };
        if removed && self.default_account(provider)?.as_deref() == Some(account) {
            let _ = self.clear_default_account(provider)?;
        }
        Ok(removed)
    }

    fn default_account_path(&self, provider: &ProviderKey) -> PathBuf {
        self.root.join(provider.as_str()).join(".default")
    }

    /// Reads the configured default account for `provider`, if any.
    ///
    /// # Errors
    ///
    /// Returns [`CredentialError`] when the marker exists but cannot be read.
    pub fn default_account(
        &self,
        provider: &ProviderKey,
    ) -> Result<Option<String>, CredentialError> {
        let path = self.default_account_path(provider);
        match fs::read_to_string(&path) {
            Ok(account) => Ok(Some(account.trim().to_owned()).filter(|s| !s.is_empty())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(CredentialError::new(&path, error.to_string())),
        }
    }

    /// Sets the default account for `provider` (must already be connected).
    ///
    /// # Errors
    ///
    /// Returns [`CredentialError`] when `account` is not connected or the
    /// marker cannot be written.
    pub fn set_default_account(
        &self,
        provider: &ProviderKey,
        account: &str,
    ) -> Result<(), CredentialError> {
        let accounts = self.accounts(provider)?;
        let path = self.default_account_path(provider);
        if !accounts.iter().any(|known| known == account) {
            return Err(CredentialError::new(
                &path,
                format!("{account} is not connected for {provider}"),
            ));
        }
        let Some(directory) = path.parent() else {
            return Err(CredentialError::new(&path, "has no parent directory"));
        };
        fs::create_dir_all(directory)
            .map_err(|error| CredentialError::new(directory, error.to_string()))?;
        fs::set_permissions(&self.root, fs::Permissions::from_mode(0o700))
            .map_err(|error| CredentialError::new(&self.root, error.to_string()))?;
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700))
            .map_err(|error| CredentialError::new(directory, error.to_string()))?;
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&path)
            .map_err(|error| CredentialError::new(&path, error.to_string()))?;
        file.write_all(account.as_bytes())
            .and_then(|()| file.write_all(b"\n"))
            .map_err(|error| CredentialError::new(&path, error.to_string()))?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
            .map_err(|error| CredentialError::new(&path, error.to_string()))?;
        Ok(())
    }

    /// Clears the configured default account for `provider`, returning whether
    /// one was set.
    ///
    /// # Errors
    ///
    /// Returns [`CredentialError`] when the marker exists but cannot be removed.
    pub fn clear_default_account(&self, provider: &ProviderKey) -> Result<bool, CredentialError> {
        let path = self.default_account_path(provider);
        match fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(CredentialError::new(&path, error.to_string())),
        }
    }

    /// Lists provider keys that currently have a credential directory on disk.
    ///
    /// # Errors
    ///
    /// Returns [`CredentialError`] when the credential root cannot be read.
    pub fn providers(&self) -> Result<Vec<ProviderKey>, CredentialError> {
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(CredentialError::new(&self.root, error.to_string())),
        };
        let mut providers = Vec::new();
        for entry in entries {
            let entry =
                entry.map_err(|error| CredentialError::new(&self.root, error.to_string()))?;
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if let Some(key) = ProviderKey::parse(name) {
                providers.push(key);
            }
        }
        providers.sort();
        Ok(providers)
    }

    fn webhook_secret_path(&self, plugin: &str) -> PathBuf {
        self.root.join("webhooks").join(format!("{plugin}.secret"))
    }

    /// Reads the stored webhook signing secret for `plugin`, if configured.
    ///
    /// # Errors
    ///
    /// Returns [`CredentialError`] when the file exists but cannot be read.
    pub fn read_webhook_secret(&self, plugin: &str) -> Result<Option<String>, CredentialError> {
        let path = self.webhook_secret_path(plugin);
        match fs::read_to_string(&path) {
            Ok(secret) => Ok(Some(secret.trim().to_owned()).filter(|s| !s.is_empty())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(CredentialError::new(&path, error.to_string())),
        }
    }

    /// Stores the webhook signing secret for `plugin` with owner-only (`0o600`) permissions.
    ///
    /// # Errors
    ///
    /// Returns [`CredentialError`] when the directory or file cannot be written.
    pub fn write_webhook_secret(&self, plugin: &str, secret: &str) -> Result<(), CredentialError> {
        let path = self.webhook_secret_path(plugin);
        let Some(directory) = path.parent() else {
            return Err(CredentialError::new(&path, "has no parent directory"));
        };
        fs::create_dir_all(directory)
            .map_err(|error| CredentialError::new(directory, error.to_string()))?;
        fs::set_permissions(&self.root, fs::Permissions::from_mode(0o700))
            .map_err(|error| CredentialError::new(&self.root, error.to_string()))?;
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700))
            .map_err(|error| CredentialError::new(directory, error.to_string()))?;
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&path)
            .map_err(|error| CredentialError::new(&path, error.to_string()))?;
        file.write_all(secret.trim().as_bytes())
            .and_then(|()| file.write_all(b"\n"))
            .map_err(|error| CredentialError::new(&path, error.to_string()))?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
            .map_err(|error| CredentialError::new(&path, error.to_string()))?;
        Ok(())
    }

    /// Removes the stored webhook signing secret for `plugin`, returning whether it existed.
    ///
    /// # Errors
    ///
    /// Returns [`CredentialError`] when the file exists but cannot be removed.
    pub fn remove_webhook_secret(&self, plugin: &str) -> Result<bool, CredentialError> {
        let path = self.webhook_secret_path(plugin);
        match fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(CredentialError::new(&path, error.to_string())),
        }
    }

    fn token_path(&self, plugin: &str) -> PathBuf {
        self.root.join("tokens").join(format!("{plugin}.secret"))
    }

    /// Reads the stored static bearer/API-key token for `plugin`, if configured.
    ///
    /// # Errors
    ///
    /// Returns [`CredentialError`] when the file exists but cannot be read.
    pub fn read_token(&self, plugin: &str) -> Result<Option<String>, CredentialError> {
        let path = self.token_path(plugin);
        match fs::read_to_string(&path) {
            Ok(token) => Ok(Some(token.trim().to_owned()).filter(|s| !s.is_empty())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(CredentialError::new(&path, error.to_string())),
        }
    }

    /// Stores a static bearer/API-key token for `plugin` with owner-only (`0o600`) permissions.
    ///
    /// # Errors
    ///
    /// Returns [`CredentialError`] when the directory or file cannot be written.
    pub fn write_token(&self, plugin: &str, token: &str) -> Result<(), CredentialError> {
        let path = self.token_path(plugin);
        let Some(directory) = path.parent() else {
            return Err(CredentialError::new(&path, "has no parent directory"));
        };
        fs::create_dir_all(directory)
            .map_err(|error| CredentialError::new(directory, error.to_string()))?;
        fs::set_permissions(&self.root, fs::Permissions::from_mode(0o700))
            .map_err(|error| CredentialError::new(&self.root, error.to_string()))?;
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700))
            .map_err(|error| CredentialError::new(directory, error.to_string()))?;
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&path)
            .map_err(|error| CredentialError::new(&path, error.to_string()))?;
        file.write_all(token.trim().as_bytes())
            .and_then(|()| file.write_all(b"\n"))
            .map_err(|error| CredentialError::new(&path, error.to_string()))?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
            .map_err(|error| CredentialError::new(&path, error.to_string()))?;
        Ok(())
    }

    /// Removes the stored static token for `plugin`, returning whether it existed.
    ///
    /// # Errors
    ///
    /// Returns [`CredentialError`] when the file exists but cannot be removed.
    pub fn remove_token(&self, plugin: &str) -> Result<bool, CredentialError> {
        let path = self.token_path(plugin);
        match fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(CredentialError::new(&path, error.to_string())),
        }
    }

    /// Returns the store rmcp's manager reads and writes for one account.
    pub fn file_store(&self, provider: &ProviderKey, account: &str) -> FileCredentialStore {
        FileCredentialStore {
            path: self.path(provider, account),
        }
    }

    /// Chooses the account a command runs as: the named one, or the only one.
    ///
    /// # Errors
    ///
    /// Returns `authentication_required` when nothing is connected,
    /// `account_ambiguous` when several are and none was named, and
    /// `not_found` when the named account is not connected.
    pub fn resolve_account(
        &self,
        manifest: &PluginManifest,
        provider: &ProviderKey,
        account: Option<&str>,
    ) -> Result<String, PluginError> {
        let plugin = &manifest.name;
        let accounts = self.accounts(provider).map_err(|error| {
            PluginError::new(ErrorCode::ConnectorUnavailable, error.to_string())
        })?;
        match account {
            Some(named) => {
                if accounts.iter().any(|known| known == named) {
                    return Ok(named.to_owned());
                }
                Err(PluginError::new(
                    ErrorCode::NotFound,
                    format!(
                        "{named} is not connected for {plugin}; run: ansi plugins connect {plugin} --account {named}"
                    ),
                ))
            }
            None => match accounts.as_slice() {
                [] => Err(PluginError::new(
                    ErrorCode::AuthenticationRequired,
                    format!("{plugin} is not connected; run: ansi plugins connect {plugin}"),
                )),
                [only] => Ok(only.clone()),
                several => {
                    if let Ok(Some(default)) = self.default_account(provider)
                        && accounts.iter().any(|known| known == &default)
                    {
                        return Ok(default);
                    }
                    Err(PluginError::new(
                        ErrorCode::AccountAmbiguous,
                        format!(
                            "{plugin} has several accounts ({}); set a default with: ansi plugins default {plugin} <account>",
                            several.join(", ")
                        ),
                    ))
                }
            },
        }
    }

    /// Builds the authorization manager for one connected account.
    ///
    /// The manager reads the account's file, refreshes through it under the
    /// file lock, and is ready to hand out bearers or to back an authorized
    /// transport.
    ///
    /// # Errors
    ///
    /// Returns `authentication_required` when the account is not connected
    /// and `connector_unavailable` when its record or the server's metadata
    /// cannot be read.
    pub async fn manager(
        &self,
        provider: OAuthProvider,
        key: &ProviderKey,
        account: &str,
        server_url: &str,
    ) -> Result<AuthorizationManager, PluginError> {
        let Some(record) = self.read(key, account).map_err(|error| {
            PluginError::new(ErrorCode::ConnectorUnavailable, error.to_string())
        })?
        else {
            return Err(PluginError::new(
                ErrorCode::AuthenticationRequired,
                format!("{account} is not connected for {key}"),
            ));
        };
        let mut manager = AuthorizationManager::new(server_url)
            .await
            .map_err(|error| {
                PluginError::new(ErrorCode::ConnectorUnavailable, error.to_string())
            })?;
        manager.set_credential_store(self.file_store(key, account));
        match provider {
            OAuthProvider::Google => manager.set_metadata(google_metadata()),
            OAuthProvider::Mcp => {
                let resolution = manager.resolve_metadata().await.map_err(|error| {
                    PluginError::new(
                        ErrorCode::ConnectorUnavailable,
                        format!("discovery failed: {error}"),
                    )
                })?;
                manager.set_metadata(resolution.metadata);
            }
        }
        manager.set_allow_missing_issuer(true);
        let mut config =
            OAuthClientConfig::new(&record.registration.client_id, PLACEHOLDER_REDIRECT);
        if let Some(secret) = &record.registration.client_secret {
            config = config.with_client_secret(secret);
        }
        manager.configure_client(config).map_err(|error| {
            PluginError::new(ErrorCode::ConnectorUnavailable, error.to_string())
        })?;
        let loaded = manager.initialize_from_store().await.map_err(|error| {
            PluginError::new(ErrorCode::ConnectorUnavailable, error.to_string())
        })?;
        if !loaded {
            return Err(PluginError::new(
                ErrorCode::AuthenticationRequired,
                format!("{account} has no usable tokens for {key}; run: ansi plugins connect"),
            ));
        }
        Ok(manager)
    }

    fn path(&self, provider: &ProviderKey, account: &str) -> PathBuf {
        self.root
            .join(provider.as_str())
            .join(format!("{}.json", encode_account(account)))
    }
}

/// The store rmcp's manager uses for one account: the record file, with
/// the lock file beside it as the refresh guard.
#[derive(Clone, Debug)]
pub struct FileCredentialStore {
    path: PathBuf,
}

impl FileCredentialStore {
    fn record(&self) -> Result<Option<StoredCredential>, AuthError> {
        read_record(&self.path).map_err(|error| AuthError::CredentialStoreError(error.to_string()))
    }
}

#[async_trait]
impl RmcpStore for FileCredentialStore {
    async fn load(&self) -> Result<Option<StoredCredentials>, AuthError> {
        let store = self.clone();
        let record = tokio::task::spawn_blocking(move || store.record())
            .await
            .map_err(|error| AuthError::CredentialStoreError(error.to_string()))??;
        let Some(record) = record else {
            return Ok(None);
        };
        let credentials = record
            .rmcp_credentials()
            .map_err(AuthError::CredentialStoreError)?;
        Ok(Some(credentials))
    }

    async fn save(&self, credentials: StoredCredentials) -> Result<(), AuthError> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            let Some(mut record) = store.record()? else {
                return Err(AuthError::CredentialStoreError(format!(
                    "{} is not connected; nothing to save into",
                    store.path.display()
                )));
            };
            record.credentials = serde_json::to_value(&credentials)
                .map_err(|error| AuthError::CredentialStoreError(error.to_string()))?;
            write_record(&store.path, &record)
                .map_err(|error| AuthError::CredentialStoreError(error.to_string()))
        })
        .await
        .map_err(|error| AuthError::CredentialStoreError(error.to_string()))?
    }

    async fn clear(&self) -> Result<(), AuthError> {
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(AuthError::CredentialStoreError(error.to_string())),
        })
        .await
        .map_err(|error| AuthError::CredentialStoreError(error.to_string()))?
    }

    async fn acquire_refresh_guard(&self) -> Result<Option<CredentialRefreshGuard>, AuthError> {
        let lock = lock_path(&self.path);
        let file = tokio::task::spawn_blocking(move || {
            let Some(directory) = lock.parent() else {
                return Err(AuthError::CredentialStoreError(
                    "the credential has no directory".to_owned(),
                ));
            };
            fs::create_dir_all(directory)
                .map_err(|error| AuthError::CredentialStoreError(error.to_string()))?;
            let file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .open(&lock)
                .map_err(|error| AuthError::CredentialStoreError(error.to_string()))?;
            file.lock()
                .map_err(|error| AuthError::CredentialStoreError(error.to_string()))?;
            Ok(file)
        })
        .await
        .map_err(|error| AuthError::CredentialStoreError(error.to_string()))??;
        Ok(Some(CredentialRefreshGuard::new(HeldLock(file))))
    }
}

struct HeldLock(File);

impl Drop for HeldLock {
    fn drop(&mut self) {
        let _unlocked = self.0.unlock();
    }
}

/// A store that keeps credentials in memory while a flow completes, before
/// the account is known and the record can be written.
#[derive(Clone, Debug, Default)]
pub struct PendingCredentialStore {
    credentials: Arc<Mutex<Option<StoredCredentials>>>,
}

impl PendingCredentialStore {
    /// Takes what the flow saved.
    pub fn take(&self) -> Option<StoredCredentials> {
        self.credentials
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }
}

#[async_trait]
impl RmcpStore for PendingCredentialStore {
    async fn load(&self) -> Result<Option<StoredCredentials>, AuthError> {
        Ok(self
            .credentials
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone())
    }

    async fn save(&self, credentials: StoredCredentials) -> Result<(), AuthError> {
        *self
            .credentials
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(credentials);
        Ok(())
    }

    async fn clear(&self) -> Result<(), AuthError> {
        self.credentials
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        Ok(())
    }
}

fn read_record(path: &Path) -> Result<Option<StoredCredential>, CredentialError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(CredentialError::new(path, error.to_string())),
    };
    let record = serde_json::from_slice(&bytes)
        .map_err(|error| CredentialError::new(path, error.to_string()))?;
    Ok(Some(record))
}

fn write_record(path: &Path, credential: &StoredCredential) -> Result<(), CredentialError> {
    let Some(directory) = path.parent() else {
        return Err(CredentialError::new(path, "has no parent directory"));
    };
    let text = serde_json::to_string_pretty(credential)
        .map_err(|error| CredentialError::new(path, error.to_string()))?;
    let temporary = directory.join(format!(
        ".{}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("credential")
    ));
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&temporary)
        .map_err(|error| CredentialError::new(&temporary, error.to_string()))?;
    file.write_all(text.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(|error| CredentialError::new(&temporary, error.to_string()))?;
    fs::rename(&temporary, path).map_err(|error| CredentialError::new(path, error.to_string()))
}

fn lock_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("credential");
    path.with_file_name(format!(".{name}.lock"))
}

fn encode_account(account: &str) -> String {
    let mut output = String::with_capacity(account.len());
    for character in account.chars() {
        let plain = character.is_ascii_alphanumeric() || "@.-_+".contains(character);
        if plain {
            output.push(character);
        } else {
            output.push_str(&format!("%{:02X}", character as u32));
        }
    }
    output
}

fn decode_account(encoded: &str) -> String {
    let mut output = String::with_capacity(encoded.len());
    let mut characters = encoded.chars().peekable();
    while let Some(character) = characters.next() {
        if character != '%' {
            output.push(character);
            continue;
        }
        let mut hex = String::new();
        for _ in 0..2 {
            if let Some(digit) = characters.next() {
                hex.push(digit);
            }
        }
        match u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
            Some(decoded) => output.push(decoded),
            None => {
                output.push('%');
                output.push_str(&hex);
            }
        }
    }
    output
}
