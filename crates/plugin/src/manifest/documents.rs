//! The raw YAML shapes a manifest deserializes into before validation.
//! Kept apart so the validated types never carry unchecked input.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::{Map, Value};

use crate::command::{ArgKind, Encoding, ThreadSpec};
use crate::permission::Permission;

use super::{AuthKind, IdentitySpec, OAuthProvider, Transport};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ManifestDocument {
    pub(super) name: String,
    pub(super) version: u32,
    pub(super) description: String,
    pub(super) skill: Option<String>,
    pub(super) server: ServerDocument,
    pub(super) auth: AuthDocument,
    #[serde(default)]
    pub(super) commands: BTreeMap<String, CommandDocument>,
    #[serde(default)]
    pub(super) tools: BTreeMap<String, crate::tool::ToolDocument>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ServerDocument {
    pub(super) transport: Transport,
    pub(super) url: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AuthDocument {
    #[serde(default)]
    pub(super) kind: AuthKind,
    pub(super) provider: OAuthProvider,
    pub(super) scopes: Vec<String>,
    pub(super) identity: Option<IdentitySpec>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CommandDocument {
    pub(super) tool: Option<String>,
    pub(super) fixed: Option<Map<String, Value>>,
    pub(super) http: Option<HttpDocument>,
    pub(super) permission: Permission,
    #[serde(default)]
    pub(super) args: Vec<ArgDocument>,
    pub(super) output: OutputDocument,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct HttpDocument {
    pub(super) method: String,
    pub(super) url: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ArgDocument {
    pub(super) field: String,
    #[serde(default)]
    pub(super) positional: bool,
    pub(super) flag: Option<String>,
    pub(super) default: Option<Value>,
    pub(super) max: Option<i64>,
    pub(super) kind: Option<ArgKind>,
    pub(super) required: Option<bool>,
    #[serde(default)]
    pub(super) repeatable: bool,
}

#[derive(Deserialize)]
#[serde(untagged)]
pub(super) enum OutputDocument {
    Word(String),
    TextField {
        text: String,
    },
    Table {
        table: Vec<String>,
        rows: String,
        cursor: Option<String>,
    },
    Thread {
        thread: ThreadSpec,
    },
    Fields {
        fields: Vec<String>,
    },
    File {
        file: String,
        encoding: Encoding,
        flag: String,
    },
}
