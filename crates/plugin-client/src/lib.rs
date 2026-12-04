#![warn(missing_docs)]
//! Host-side plugin inventory, OAuth authorization, file-locked credential
//! storage, and HTTP/stdio MCP clients.
//!
//! Sits directly above `ansi-plugin` (pure manifest & permission model) and
//! below `ansi-host` (which mounts discovered tools into the 9P namespace and
//! manages shell leases).

pub mod authorize;
pub mod credentials;
pub mod mcp;
pub mod store;

pub use authorize::{
    Authorized, DiscoveryMetadata, OAuthError, Offline, Registration, authorize, discover,
    google_identity, google_registration, open_in_browser,
};
pub use credentials::{
    CredentialError, CredentialStore, FileCredentialStore, PendingCredentialStore, ProviderKey,
    StoredCredential,
};
pub use mcp::{ConnectionPlan, McpError, McpPluginClient, McpServerMetadata, McpToolDescriptor};
pub use store::{
    InstalledPlugin, InvalidPlugin, PluginInventory, PluginStoreError, discover_plugin_inventory,
    discover_plugins, installed_plugins, plugins_dir, read_plugin, workspace_plugins_dir,
};
