//! The raw YAML shapes a manifest deserializes into before validation.
//! Kept apart so the validated types never carry unchecked input.

use std::collections::BTreeMap;

use serde::Deserialize;

use crate::Permission;

use super::{AuthKind, IdentitySpec, OAuthProvider, StdioCwd};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ManifestDocument {
    pub(super) name: String,
    pub(super) version: u32,
    pub(super) description: String,
    pub(super) mcp: Option<McpDocument>,
    pub(super) auth: Option<AuthEntryDocument>,
    #[serde(default)]
    pub(super) headers: BTreeMap<String, String>,
    #[serde(default)]
    pub(super) tools: BTreeMap<String, Permission>,
    pub(super) hooks: Option<HooksDocument>,
    pub(super) policy: Option<String>,
    pub(super) webhook: Option<WebhookDocument>,
    pub(super) listener: Option<ListenerDocument>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub(super) struct HooksDocument {
    pub(super) before_call: Option<HookCommand>,
    pub(super) after_call: Option<HookCommand>,
    #[serde(default)]
    pub(super) env: Vec<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
pub(super) enum HookCommand {
    Executable(String),
    Arguments(Vec<String>),
}

#[derive(Deserialize)]
#[serde(untagged)]
pub(super) enum McpDocument {
    Http(String),
    Stdio(StdioMcpDocument),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StdioMcpDocument {
    pub(super) command: Vec<String>,
    #[serde(default)]
    pub(super) env: Vec<String>,
    #[serde(default)]
    pub(super) cwd: StdioCwd,
}

#[derive(Deserialize)]
#[serde(untagged)]
pub(super) enum AuthEntryDocument {
    Word(String),
    Map(AuthDocument),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WebhookDocument {
    #[serde(default)]
    pub(super) verify: WebhookVerifyDocument,
    pub(super) event: String,
    pub(super) idempotency: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(untagged)]
pub(super) enum WebhookVerifyDocument {
    Word(String),
    Hmac {
        hmac_sha256: String,
        #[serde(default)]
        prefix: Option<String>,
    },
    #[default]
    DefaultNone,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ListenerDocument {
    pub(super) command: Vec<String>,
    #[serde(default)]
    pub(super) http: bool,
    #[serde(default)]
    pub(super) env: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AuthDocument {
    #[serde(default)]
    pub(super) kind: AuthKind,
    pub(super) provider: Option<OAuthProvider>,
    #[serde(default)]
    pub(super) scopes: Vec<String>,
    pub(super) identity: Option<IdentitySpec>,
    pub(super) client_id: Option<String>,
    pub(super) client_id_env: Option<String>,
    pub(super) client_secret_env: Option<String>,
    pub(super) env: Option<String>,
    pub(super) header: Option<String>,
    pub(super) prefix: Option<String>,
}
