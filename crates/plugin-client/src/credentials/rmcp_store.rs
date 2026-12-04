//! `rmcp` authorization-manager credential store adapters: file-backed with an
//! exclusive lock file beside the record, plus an in-memory store for pending
//! OAuth flows before the account identity is known.

use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use rmcp::transport::auth::{
    AuthError, CredentialRefreshGuard, CredentialStore as RmcpStore, StoredCredentials,
};

use super::{StoredCredential, lock_path, read_record, write_record};

/// The store rmcp's manager uses for one account: the record file, with
/// the lock file beside it as the refresh guard.
#[derive(Clone, Debug)]
pub struct FileCredentialStore {
    path: PathBuf,
}

impl FileCredentialStore {
    pub(super) fn new(path: PathBuf) -> Self {
        Self { path }
    }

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
