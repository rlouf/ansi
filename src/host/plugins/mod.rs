//! External-service plugins: installed manifests, the service that serves
//! them to shells, and the wire between a shim and the service.
//!
//! The model reaches a plugin as a program on its shell's PATH. That program
//! is the `ansi` binary run under the plugin's name, which forwards the
//! command line over a Unix socket to the service in this process. The service
//! checks policy, attaches the credential, performs the call against the
//! plugin's MCP server, renders the result, and journals the call under the
//! shell's own tool-call event.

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
pub use protocol::{InvokeReply, InvokeRequest, ReplyFile, SOCKET_VARIABLE, TOKEN_VARIABLE};
pub use service::{
    CALL_COMPLETED_EVENT, CALL_FAILED_EVENT, CALL_STARTED_EVENT, LazyPluginService, LeaseRequest,
    OwnedLease, PluginJournal, PluginService, ServiceConfig, ServiceError, ShellLease,
    WEB_COMPLETED_EVENT, WEB_FAILED_EVENT, WEB_STARTED_EVENT,
};
pub use store::{InstalledPlugin, PluginStoreError, installed_plugins, plugins_dir, read_plugin};
