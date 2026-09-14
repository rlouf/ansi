//! Installs service packages, manages credentials, and leases filesystem access.
//! MCP execution uses the shared journaled service namespace. The native call
//! helper reaches that namespace through this broker; the VM uses its 9P mount.

pub mod authorize;
pub mod credentials;
pub mod protocol;
pub mod service;
pub mod store;

pub use authorize::{
    Authorized, DiscoveryMetadata, OAuthError, Offline, Registration, authorize, discover,
    google_identity, google_registration, open_in_browser,
};
pub use credentials::{
    CredentialError, CredentialStore, FileCredentialStore, PendingCredentialStore, ProviderKey,
    StoredCredential,
};
pub use protocol::{InvokeReply, InvokeRequest, ReplyData, SOCKET_VARIABLE, TOKEN_VARIABLE};
pub use service::{
    CALL_COMPLETED_EVENT, CALL_FAILED_EVENT, CALL_STARTED_EVENT, LazyPluginService, LeaseRequest,
    OwnedLease, PluginJournal, PluginService, ServiceConfig, ServiceError, ShellLease,
    WEB_COMPLETED_EVENT, WEB_FAILED_EVENT, WEB_STARTED_EVENT,
};
pub use store::{InstalledPlugin, PluginStoreError, installed_plugins, plugins_dir, read_plugin};
