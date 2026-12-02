//! The raw YAML shapes a manifest deserializes into before validation.
//! Kept apart so the validated types never carry unchecked input.

use std::collections::BTreeMap;

use serde::Deserialize;

use crate::Permission;

use super::{AuthKind, IdentitySpec, OAuthProvider};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ManifestDocument {
    pub(super) name: String,
    pub(super) version: u32,
    pub(super) description: String,
    pub(super) skill: Option<String>,
    pub(super) mcp: Option<String>,
    pub(super) auth: Option<AuthDocument>,
    #[serde(default)]
    pub(super) tools: BTreeMap<String, Permission>,
    pub(super) webhook: Option<WebhookDocument>,
    pub(super) listener: Option<ListenerDocument>,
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
    #[serde(default)]
    pub(super) provider: OAuthProvider,
    #[serde(default)]
    pub(super) scopes: Vec<String>,
    pub(super) identity: Option<IdentitySpec>,
}
