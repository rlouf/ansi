//! Installs service packages, manages credentials, and leases filesystem access.
//! MCP execution uses the shared journaled service namespace. A person's
//! shell reaches that namespace with its lease's token as its name on the
//! private 9P socket; the VM uses its mount.

pub mod authorize;
pub mod credentials;
pub mod mcp;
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
pub use service::{
    CALL_COMPLETED_EVENT, CALL_FAILED_EVENT, CALL_STARTED_EVENT, DiscoveredPlugins,
    LazyPluginService, LeaseRequest, MountedTool, OwnedLease, PluginJournal, PluginService,
    SOCKET_VARIABLE, ServiceConfig, ServiceError, ShellLease, TOKEN_VARIABLE, UnavailablePlugin,
};
pub use store::{
    InstalledPlugin, InvalidPlugin, PluginInventory, PluginStoreError, discover_plugin_inventory,
    discover_plugins, installed_plugins, plugins_dir, read_plugin, workspace_plugins_dir,
};
