//! Plugin packages declare authentication, tool permissions, and input policies.
//! The host supplies execution through its shared service namespace. Version-two
//! command declarations are accepted only to migrate their policies on load.

#![doc = include_str!("../README.md")]

mod catalogue;
mod command;
mod invocation;
mod manifest;
mod permission;
mod tool;
pub use tool::ToolPolicy;

pub use catalogue::{ToolCatalogue, ToolSpec};
pub use command::{
    ArgKind, ArgSpec, Backend, CommandSpec, Encoding, HttpSpec, OutputSpec, ThreadSpec,
};
pub use invocation::{ErrorCode, PluginError};
pub use manifest::{
    kebab_case, parse_manifest, AuthKind, AuthSpec, IdentitySpec, ManifestError, OAuthProvider,
    PluginManifest, PluginName, ServerSpec, Transport, MANIFEST_VERSION,
};
pub use permission::{decide, Decision, Grants, Permission, Source};
