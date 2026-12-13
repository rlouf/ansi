//! Plugin packages declare MCP endpoints, authentication, tool permissions,
//! declarative webhooks, and supervised event listeners. The host supplies
//! execution through its shared service namespace and HTTP bridge.

#![doc = include_str!("../README.md")]

mod catalogue;
mod invocation;
mod manifest;
mod permission;

pub use catalogue::{ToolCatalogue, ToolSpec};
pub use invocation::{ErrorCode, PluginError};
pub use manifest::{
    AuthKind, AuthSpec, CallHooks, IdentitySpec, ListenerSpec, MANIFEST_VERSION, ManifestError,
    McpSpec, OAuthClientSpec, OAuthProvider, PluginManifest, PluginName, StdioCwd, StdioMcpSpec,
    WebhookSpec, WebhookVerify, parse_manifest,
};
pub use permission::{Decision, Grants, Permission, Source, decide};
