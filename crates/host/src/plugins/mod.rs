//! Installs service packages, manages credentials, and leases filesystem access.
//! MCP execution uses the shared journaled service namespace. A person's
//! shell reaches that namespace with its lease's token as its name on the
//! private 9P socket; the VM uses its mount.

pub use ansi_plugin_client::{
    Authorized, CredentialError, CredentialStore, DiscoveryMetadata, FileCredentialStore,
    InstalledPlugin, InvalidPlugin, OAuthError, Offline, PendingCredentialStore, PluginInventory,
    PluginStoreError, ProviderKey, Registration, StoredCredential, authorize, credentials,
    discover, discover_plugin_inventory, discover_plugins, google_identity, google_registration,
    installed_plugins, mcp, open_in_browser, plugins_dir, read_plugin, store,
    workspace_plugins_dir,
};

pub mod service;

pub use service::{
    CALL_COMPLETED_EVENT, CALL_FAILED_EVENT, CALL_STARTED_EVENT, DiscoveredPlugins,
    LazyPluginService, LeaseRequest, MountedTool, OwnedLease, PluginJournal, PluginService,
    SOCKET_VARIABLE, ServiceConfig, ServiceError, ShellLease, TOKEN_VARIABLE, UnavailablePlugin,
};
