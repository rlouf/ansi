//! Where a plugin's connected accounts and their tokens are kept.
//!
//! One file per account under `~/.ansi/credentials/<plugin>/`, readable by
//! its owner only, rewritten atomically under a lock so a REPL and a server
//! refreshing the same token do not race. The token is attached to a
//! request by the broker and never handed to a shell.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use ansi_plugin::{ErrorCode, OAuthProvider, PluginError, PluginManifest, PluginName};
use fs2::FileExt;
use serde::{Deserialize, Serialize};

use super::broker::{AccessToken, TokenSource};
use super::oauth::{self, Registration};

const EXPIRY_MARGIN_SECONDS: u64 = 300;

/// One connected account.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredCredential {
    /// The account, as the provider names it.
    pub account: String,
    /// The provider.
    pub provider: OAuthProvider,
    /// The registration the tokens were issued to, needed to refresh.
    pub registration: Registration,
    /// The token endpoint to refresh at.
    pub token_url: String,
    /// The bearer.
    pub access_token: String,
    /// The refresh token, when one was issued.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    /// When the bearer expires, as seconds since the Unix epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
    /// The scopes granted.
    #[serde(default)]
    pub scopes: Vec<String>,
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

    /// Lists the accounts connected for a plugin, sorted.
    ///
    /// # Errors
    ///
    /// Returns [`CredentialError`] when the plugin's directory cannot be read.
    pub fn accounts(&self, plugin: &PluginName) -> Result<Vec<String>, CredentialError> {
        let directory = self.root.join(plugin.as_str());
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
            accounts.push(decode_account(account));
        }
        accounts.sort();
        Ok(accounts)
    }

    /// Reads one account's credential.
    ///
    /// # Errors
    ///
    /// Returns [`CredentialError`] when the file exists but cannot be read or
    /// parsed.
    pub fn read(
        &self,
        plugin: &PluginName,
        account: &str,
    ) -> Result<Option<StoredCredential>, CredentialError> {
        let path = self.path(plugin, account);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(CredentialError::new(&path, error.to_string())),
        };
        let credential = serde_json::from_slice(&bytes)
            .map_err(|error| CredentialError::new(&path, error.to_string()))?;
        Ok(Some(credential))
    }

    /// Writes one account's credential, owner-readable only.
    ///
    /// # Errors
    ///
    /// Returns [`CredentialError`] when the directory or file cannot be
    /// written.
    pub fn write(
        &self,
        plugin: &PluginName,
        credential: &StoredCredential,
    ) -> Result<(), CredentialError> {
        let path = self.path(plugin, &credential.account);
        let Some(directory) = path.parent() else {
            return Err(CredentialError::new(&path, "has no parent directory"));
        };
        fs::create_dir_all(directory)
            .map_err(|error| CredentialError::new(directory, error.to_string()))?;
        fs::set_permissions(&self.root, fs::Permissions::from_mode(0o700))
            .map_err(|error| CredentialError::new(&self.root, error.to_string()))?;
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700))
            .map_err(|error| CredentialError::new(directory, error.to_string()))?;
        let text = serde_json::to_string_pretty(credential)
            .map_err(|error| CredentialError::new(&path, error.to_string()))?;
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
        fs::rename(&temporary, &path)
            .map_err(|error| CredentialError::new(&path, error.to_string()))
    }

    /// Removes one account's credential and reports whether it existed.
    ///
    /// # Errors
    ///
    /// Returns [`CredentialError`] when the file exists but cannot be removed.
    pub fn remove(&self, plugin: &PluginName, account: &str) -> Result<bool, CredentialError> {
        let path = self.path(plugin, account);
        match fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(CredentialError::new(&path, error.to_string())),
        }
    }

    fn path(&self, plugin: &PluginName, account: &str) -> PathBuf {
        self.root
            .join(plugin.as_str())
            .join(format!("{}.json", encode_account(account)))
    }

    fn lock(&self, plugin: &PluginName, account: &str) -> Result<File, CredentialError> {
        let path = self
            .root
            .join(plugin.as_str())
            .join(format!(".{}.lock", encode_account(account)));
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)
            .map_err(|error| CredentialError::new(&path, error.to_string()))?;
        file.lock_exclusive()
            .map_err(|error| CredentialError::new(&path, error.to_string()))?;
        Ok(file)
    }

    /// Returns a usable bearer for the account, refreshing it when it is
    /// about to expire.
    ///
    /// # Errors
    ///
    /// Returns [`PluginError`] with `authentication_required` when nothing is
    /// connected or the refresh was refused, `account_ambiguous` when several
    /// accounts are connected and none was named, and `not_found` when the
    /// named account is not connected.
    pub fn bearer(
        &self,
        manifest: &PluginManifest,
        account: Option<&str>,
    ) -> Result<AccessToken, PluginError> {
        let plugin = &manifest.name;
        let accounts = self.accounts(plugin).map_err(|error| {
            PluginError::new(ErrorCode::ConnectorUnavailable, error.to_string())
        })?;
        let account = match account {
            Some(named) => {
                if !accounts.iter().any(|known| known == named) {
                    return Err(PluginError::new(
                        ErrorCode::NotFound,
                        format!(
                            "{named} is not connected for {plugin}; run: ansi plugins connect {plugin} --account {named}"
                        ),
                    ));
                }
                named.to_owned()
            }
            None => match accounts.as_slice() {
                [] => {
                    return Err(PluginError::new(
                        ErrorCode::AuthenticationRequired,
                        format!("{plugin} is not connected; run: ansi plugins connect {plugin}"),
                    ));
                }
                [only] => only.clone(),
                several => {
                    return Err(PluginError::new(
                        ErrorCode::AccountAmbiguous,
                        format!(
                            "{plugin} has several accounts; pass --account with one of: {}",
                            several.join(", ")
                        ),
                    ));
                }
            },
        };
        let _lock = self.lock(plugin, &account).map_err(|error| {
            PluginError::new(ErrorCode::ConnectorUnavailable, error.to_string())
        })?;
        let Some(credential) = self.read(plugin, &account).map_err(|error| {
            PluginError::new(ErrorCode::ConnectorUnavailable, error.to_string())
        })?
        else {
            return Err(PluginError::new(
                ErrorCode::AuthenticationRequired,
                format!("{plugin} is not connected; run: ansi plugins connect {plugin}"),
            ));
        };
        let credential = if is_expiring(credential.expires_at) {
            self.refreshed(plugin, credential)?
        } else {
            credential
        };
        Ok(AccessToken {
            account: credential.account,
            secret: credential.access_token,
            headers: Vec::new(),
        })
    }

    fn refreshed(
        &self,
        plugin: &PluginName,
        credential: StoredCredential,
    ) -> Result<StoredCredential, PluginError> {
        let Some(refresh_token) = credential.refresh_token.as_deref() else {
            return Err(PluginError::new(
                ErrorCode::AuthenticationRequired,
                format!(
                    "{plugin}'s token expired and cannot be refreshed; run: ansi plugins connect {plugin}"
                ),
            ));
        };
        let authorized = oauth::refresh(&credential.token_url, &credential.registration, refresh_token)
            .map_err(|error| {
                PluginError::new(
                    ErrorCode::AuthenticationRequired,
                    format!("{plugin}'s token could not be refreshed ({error}); run: ansi plugins connect {plugin}"),
                )
            })?;
        let mut credential = credential;
        credential.access_token = authorized.access_token;
        credential.expires_at = authorized.expires_at;
        if let Some(refresh_token) = authorized.refresh_token {
            credential.refresh_token = Some(refresh_token);
        }
        if !authorized.scopes.is_empty() {
            credential.scopes = authorized.scopes;
        }
        self.write(plugin, &credential).map_err(|error| {
            PluginError::new(ErrorCode::ConnectorUnavailable, error.to_string())
        })?;
        Ok(credential)
    }
}

impl TokenSource for CredentialStore {
    fn access_token(
        &self,
        manifest: &PluginManifest,
        account: Option<&str>,
    ) -> Result<AccessToken, PluginError> {
        self.bearer(manifest, account)
    }
}

fn is_expiring(expires_at: Option<u64>) -> bool {
    let Some(expires_at) = expires_at else {
        return false;
    };
    oauth::unix_now() + EXPIRY_MARGIN_SECONDS >= expires_at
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
