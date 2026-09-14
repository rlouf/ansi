//! The plugin manifest: identity, server, authentication, and curated commands.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use ansi_substrate::{Hash, hash_bytes};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::command::{
    ArgKind, ArgSpec, Backend, CommandSpec, Encoding, HttpSpec, OutputSpec, ThreadSpec,
};
use crate::permission::Permission;

/// The manifest format this crate reads.
pub const MANIFEST_VERSION: u32 = 3;

/// Why a manifest document is not a valid plugin declaration.
///
/// # Examples
///
/// ```
/// let error = ansi_plugin::parse_manifest(b"name: [").unwrap_err();
/// assert_eq!(error.field(), None);
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManifestError {
    field: Option<String>,
    message: String,
}

impl ManifestError {
    fn new(field: Option<&str>, message: impl Into<String>) -> Self {
        ManifestError {
            field: field.map(str::to_owned),
            message: message.into(),
        }
    }

    /// Returns the dotted path of the offending field, when one is known.
    pub fn field(&self) -> Option<&str> {
        self.field.as_deref()
    }

    /// Returns the message.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for ManifestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.field {
            Some(field) => write!(formatter, "{field}: {}", self.message),
            None => formatter.write_str(&self.message),
        }
    }
}

impl std::error::Error for ManifestError {}

/// A validated plugin name: lowercase letters, digits, and hyphens.
///
/// The name is the program the model runs and the directory the plugin is
/// installed under, so it is validated once here.
///
/// # Examples
///
/// ```
/// use ansi_plugin::PluginName;
///
/// assert!(PluginName::new("gmail").is_ok());
/// assert!(PluginName::new("Gmail").is_err());
/// assert!(PluginName::new("ansi").is_err());
/// ```
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct PluginName(String);

impl PluginName {
    /// Validates a name.
    ///
    /// # Errors
    ///
    /// Returns [`ManifestError`] when the name is empty, has characters other
    /// than lowercase letters, digits, and hyphens, starts or ends with a
    /// hyphen, or is `ansi`, which is the multicall binary's own name.
    pub fn new(name: impl Into<String>) -> Result<Self, ManifestError> {
        let name = name.into();
        if name.is_empty() {
            return Err(ManifestError::new(Some("name"), "must not be empty"));
        }
        if name == "ansi" {
            return Err(ManifestError::new(Some("name"), "ansi is reserved"));
        }
        if name.starts_with('-') || name.ends_with('-') {
            return Err(ManifestError::new(
                Some("name"),
                "must not start or end with a hyphen",
            ));
        }
        for character in name.chars() {
            let allowed =
                character.is_ascii_lowercase() || character.is_ascii_digit() || character == '-';
            if !allowed {
                return Err(ManifestError::new(
                    Some("name"),
                    "must use lowercase letters, digits, and hyphens",
                ));
            }
        }
        Ok(PluginName(name))
    }

    /// Returns the name as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for PluginName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// How the host reaches the plugin's server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerSpec {
    /// The transport; only HTTP exists today.
    pub transport: Transport,
    /// The server URL.
    pub url: String,
}

/// The transports a server may be reached over.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Transport {
    /// MCP over HTTP, the token on each request.
    Http,
}

/// How the host authenticates the user to the server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthSpec {
    /// The authentication kind; only OAuth 2.0 exists today.
    pub kind: AuthKind,
    /// The identity provider, which fixes the endpoints and the registration.
    pub provider: OAuthProvider,
    /// The scopes the read commands need, requested at connect time.
    pub scopes: Vec<String>,
    /// A tool whose result names the connected account, when the provider
    /// offers no identity endpoint of its own.
    pub identity: Option<IdentitySpec>,
}

/// A tool call that names the account behind a connection.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdentitySpec {
    /// The tool to call with no arguments.
    pub tool: String,
    /// The field of its result holding the account name.
    pub field: String,
}

/// The identity providers the host knows how to authorize against.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OAuthProvider {
    /// Google accounts, through Google's OAuth 2.0 endpoints.
    Google,
    /// The server's own authorization, discovered from its metadata as the
    /// MCP specification describes, registering the client dynamically.
    Mcp,
}

/// The authentication kinds a plugin may declare.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthKind {
    #[default]
    /// OAuth 2.0 authorization code with PKCE, run by the host.
    Oauth2,
}

/// A validated plugin declaration.
///
/// # Examples
///
/// ```
/// let source = br#"
/// name: echo
/// version: 2
/// description: Echoes.
/// server: {transport: http, url: https://example.test/mcp}
/// auth: {provider: google, scopes: [read]}
/// commands:
///   say:
///     tool: say
///     permission: read
///     args:
///       - {field: text, positional: true}
///     output: text
/// "#;
/// let manifest = ansi_plugin::parse_manifest(source).unwrap();
/// assert_eq!(manifest.name.as_str(), "echo");
/// assert!(manifest.tools.contains_key("say"));
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginManifest {
    /// The package name and filesystem tool namespace.
    pub name: PluginName,
    /// The manifest format version.
    pub version: u32,
    /// One line shown by `ansi plugins list`.
    pub description: String,
    /// The skill file beside the manifest, if any.
    pub skill: Option<String>,
    /// The server.
    pub server: ServerSpec,
    /// The authentication.
    pub auth: AuthSpec,
    /// The permissions and input restrictions keyed by MCP tool name.
    pub tools: BTreeMap<String, Vec<crate::ToolPolicy>>,
    /// The identity of the exact manifest bytes.
    pub content_address: Hash,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestDocument {
    name: String,
    version: u32,
    description: String,
    skill: Option<String>,
    server: ServerDocument,
    auth: AuthDocument,
    #[serde(default)]
    commands: BTreeMap<String, CommandDocument>,
    #[serde(default)]
    tools: BTreeMap<String, crate::tool::ToolDocument>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ServerDocument {
    transport: Transport,
    url: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AuthDocument {
    #[serde(default)]
    kind: AuthKind,
    provider: OAuthProvider,
    scopes: Vec<String>,
    identity: Option<IdentitySpec>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CommandDocument {
    tool: Option<String>,
    fixed: Option<Map<String, Value>>,
    http: Option<HttpDocument>,
    permission: Permission,
    #[serde(default)]
    args: Vec<ArgDocument>,
    output: OutputDocument,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HttpDocument {
    method: String,
    url: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ArgDocument {
    field: String,
    #[serde(default)]
    positional: bool,
    flag: Option<String>,
    default: Option<Value>,
    max: Option<i64>,
    kind: Option<ArgKind>,
    required: Option<bool>,
    #[serde(default)]
    repeatable: bool,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum OutputDocument {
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

/// Parses and validates a manifest from its exact YAML bytes.
///
/// # Errors
///
/// Returns [`ManifestError`] when the bytes are not UTF-8 YAML of the
/// expected shape, or when a declaration is inconsistent: a command with
/// both or neither of `tool` and `http`, duplicate flags or positions, a
/// URL template naming an argument that does not exist, a `maps` target that
/// collides with a `fixed` key, or an invalid name.
///
/// # Examples
///
/// ```
/// let error = ansi_plugin::parse_manifest(b"name: gmail\n").unwrap_err();
/// assert!(error.to_string().contains("version"));
/// ```
pub fn parse_manifest(source: &[u8]) -> Result<PluginManifest, ManifestError> {
    let content_address = hash_bytes(source);
    let text = std::str::from_utf8(source)
        .map_err(|_| ManifestError::new(None, "manifest is not valid UTF-8"))?;
    let document: ManifestDocument =
        yaml_serde::from_str(text).map_err(|error| ManifestError::new(None, error.to_string()))?;
    let ManifestDocument {
        name,
        version,
        description,
        skill,
        server,
        auth,
        commands,
        tools,
    } = document;

    let name = PluginName::new(name)?;
    if version != 2 && version != MANIFEST_VERSION {
        return Err(ManifestError::new(
            Some("version"),
            format!("must be 2 or {MANIFEST_VERSION}"),
        ));
    }
    if description.trim().is_empty() {
        return Err(ManifestError::new(Some("description"), "must not be empty"));
    }
    if let Some(skill) = &skill {
        if skill.is_empty() || skill.contains('/') || skill.contains('\\') {
            return Err(ManifestError::new(
                Some("skill"),
                "must be a file name beside the manifest",
            ));
        }
    }
    let ServerDocument { transport, url } = server;
    if !is_secure_url(&url) {
        return Err(ManifestError::new(Some("server.url"), "must use https"));
    }
    let server = ServerSpec { transport, url };
    let AuthDocument {
        kind,
        provider,
        scopes,
        identity,
    } = auth;
    if let Some(identity) = &identity {
        if identity.tool.is_empty() || identity.field.is_empty() {
            return Err(ManifestError::new(
                Some("auth.identity"),
                "must name a tool and a field",
            ));
        }
    }
    if scopes.is_empty() {
        return Err(ManifestError::new(
            Some("auth.scopes"),
            "must list at least one scope",
        ));
    }
    let auth = AuthSpec {
        kind,
        provider,
        scopes,
        identity,
    };
    if commands.is_empty() && tools.is_empty() {
        return Err(ManifestError::new(
            Some("commands"),
            "must declare at least one tool",
        ));
    }
    if version == 3 && !commands.is_empty() {
        return Err(ManifestError::new(
            Some("commands"),
            "version 3 uses tools, not CLI commands",
        ));
    }
    if !tools.is_empty() && !commands.is_empty() {
        return Err(ManifestError::new(
            Some("tools"),
            "cannot mix tools and legacy commands",
        ));
    }
    let mut policies: BTreeMap<String, Vec<crate::ToolPolicy>> = BTreeMap::new();
    for (name, document) in tools {
        if name.is_empty()
            || name.len() > 128
            || name == "."
            || name == ".."
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
        {
            return Err(ManifestError::new(Some("tools"), "invalid tool name"));
        }
        let entries = match document {
            crate::tool::ToolDocument::One(policy) => vec![policy],
            crate::tool::ToolDocument::Several(policies) => policies,
        };
        if entries.is_empty() {
            return Err(ManifestError::new(
                Some("tools"),
                "tool policy must not be empty",
            ));
        }
        for policy in &entries {
            jsonschema::options()
                .with_draft(jsonschema::Draft::Draft202012)
                .build(&policy.input_schema)
                .map_err(|error| ManifestError::new(Some("tools"), error.to_string()))?;
        }
        policies.insert(name, entries);
    }
    for (command_name, document) in commands {
        validate_command_name(&command_name)?;
        let command = validate_command(&command_name, document)?;
        if let Some((tool, policy)) = crate::tool::legacy_policy(&command) {
            policies.entry(tool).or_default().push(policy);
        }
    }

    Ok(PluginManifest {
        name,
        version,
        description,
        skill,
        server,
        auth,
        tools: policies,
        content_address,
    })
}

fn validate_command_name(name: &str) -> Result<(), ManifestError> {
    let field = format!("commands.{name}");
    if name.is_empty() {
        return Err(ManifestError::new(Some(&field), "must not be empty"));
    }
    for segment in name.split('.') {
        if segment.is_empty() {
            return Err(ManifestError::new(
                Some(&field),
                "segments must not be empty",
            ));
        }
        for character in segment.chars() {
            let allowed =
                character.is_ascii_lowercase() || character.is_ascii_digit() || character == '-';
            if !allowed {
                return Err(ManifestError::new(
                    Some(&field),
                    "segments must use lowercase letters, digits, and hyphens",
                ));
            }
        }
    }
    Ok(())
}

fn validate_command(name: &str, document: CommandDocument) -> Result<CommandSpec, ManifestError> {
    let prefix = format!("commands.{name}");
    let CommandDocument {
        tool,
        fixed,
        http,
        permission,
        args,
        output,
    } = document;

    let backend = match (tool, http) {
        (Some(tool), None) => {
            if tool.is_empty() {
                return Err(ManifestError::new(
                    Some(&format!("{prefix}.tool")),
                    "must not be empty",
                ));
            }
            Backend::Tool {
                tool,
                fixed: fixed.unwrap_or_default(),
            }
        }
        (None, Some(HttpDocument { method, url })) => {
            if fixed.is_some() {
                return Err(ManifestError::new(
                    Some(&format!("{prefix}.fixed")),
                    "applies to tool commands only",
                ));
            }
            let method = method.to_ascii_uppercase();
            if method != "GET" {
                return Err(ManifestError::new(
                    Some(&format!("{prefix}.http.method")),
                    "only GET is supported",
                ));
            }
            if !is_secure_url(&url) {
                return Err(ManifestError::new(
                    Some(&format!("{prefix}.http.url")),
                    "must use https",
                ));
            }
            Backend::Http(HttpSpec { method, url })
        }
        (Some(_), Some(_)) => {
            return Err(ManifestError::new(
                Some(&prefix),
                "declares both tool and http; choose one",
            ));
        }
        (None, None) => {
            return Err(ManifestError::new(
                Some(&prefix),
                "declares neither tool nor http",
            ));
        }
    };

    let mut fields = BTreeSet::new();
    let mut flags = BTreeSet::new();
    let mut validated_args = Vec::new();
    for document in args {
        let ArgDocument {
            field: arg_field,
            positional,
            flag,
            default,
            max,
            kind,
            required,
            repeatable,
        } = document;
        let location = format!("{prefix}.args.{arg_field}");
        if arg_field.is_empty() {
            return Err(ManifestError::new(
                Some(&format!("{prefix}.args")),
                "an argument must name its field",
            ));
        }
        if !fields.insert(arg_field.clone()) {
            return Err(ManifestError::new(
                Some(&location),
                "the field is declared twice",
            ));
        }
        let kind = kind.unwrap_or(ArgKind::String);
        let flag = if positional {
            if flag.is_some() {
                return Err(ManifestError::new(
                    Some(&location),
                    "a positional argument has no flag",
                ));
            }
            if repeatable {
                return Err(ManifestError::new(
                    Some(&location),
                    "positional arguments cannot repeat",
                ));
            }
            match kind {
                ArgKind::Bool => {
                    return Err(ManifestError::new(
                        Some(&location),
                        "positional arguments cannot be booleans",
                    ));
                }
                ArgKind::String | ArgKind::Int | ArgKind::File => {}
            }
            None
        } else {
            let flag = flag.unwrap_or_else(|| kebab_case(&arg_field));
            validate_flag(&location, &flag)?;
            if !flags.insert(flag.clone()) {
                return Err(ManifestError::new(
                    Some(&location),
                    format!("--{flag} is declared twice"),
                ));
            }
            Some(flag)
        };
        match (kind, &default) {
            (ArgKind::Int, Some(Value::Number(number))) => {
                if number.as_i64().is_none() {
                    return Err(ManifestError::new(
                        Some(&location),
                        "default must be an integer",
                    ));
                }
            }
            (ArgKind::Int, Some(_)) => {
                return Err(ManifestError::new(
                    Some(&location),
                    "default must be an integer",
                ));
            }
            (ArgKind::String | ArgKind::File, Some(Value::String(_))) => {}
            (ArgKind::String | ArgKind::File, Some(_)) => {
                return Err(ManifestError::new(
                    Some(&location),
                    "default must be a string",
                ));
            }
            (ArgKind::Bool, Some(_)) => {
                return Err(ManifestError::new(
                    Some(&location),
                    "booleans default to false",
                ));
            }
            (_, None) => {}
        }
        if max.is_some() {
            match kind {
                ArgKind::Int => {}
                ArgKind::String | ArgKind::Bool | ArgKind::File => {
                    return Err(ManifestError::new(
                        Some(&location),
                        "max applies to integers only",
                    ));
                }
            }
        }
        let required = required.unwrap_or(positional);
        validated_args.push(ArgSpec {
            field: arg_field,
            positional,
            flag,
            default,
            max,
            kind,
            required,
            repeatable,
        });
    }
    let targets = fields;

    match &backend {
        Backend::Tool { fixed, .. } => {
            for key in fixed.keys() {
                if targets.contains(key) {
                    return Err(ManifestError::new(
                        Some(&format!("{prefix}.fixed.{key}")),
                        "collides with an argument",
                    ));
                }
            }
        }
        Backend::Http(HttpSpec { url, .. }) => {
            for placeholder in placeholders(url) {
                if !targets.contains(&placeholder) {
                    return Err(ManifestError::new(
                        Some(&format!("{prefix}.http.url")),
                        format!("names {{{placeholder}}}, which is not an argument"),
                    ));
                }
            }
        }
    }

    let output = match output {
        OutputDocument::Word(word) => {
            if word != "text" {
                return Err(ManifestError::new(
                    Some(&format!("{prefix}.output")),
                    format!("unknown renderer {word}"),
                ));
            }
            OutputSpec::Text
        }
        OutputDocument::Table {
            table,
            rows,
            cursor,
        } => {
            if table.is_empty() {
                return Err(ManifestError::new(
                    Some(&format!("{prefix}.output.table")),
                    "must list at least one column",
                ));
            }
            OutputSpec::Table {
                columns: table,
                rows,
                cursor,
            }
        }
        OutputDocument::TextField { text } => {
            if text.is_empty() {
                return Err(ManifestError::new(
                    Some(&format!("{prefix}.output.text")),
                    "must name a field",
                ));
            }
            OutputSpec::TextField(text)
        }
        OutputDocument::Thread { thread } => OutputSpec::Thread(thread),
        OutputDocument::Fields { fields } => {
            if fields.is_empty() {
                return Err(ManifestError::new(
                    Some(&format!("{prefix}.output.fields")),
                    "must list at least one field",
                ));
            }
            OutputSpec::Fields(fields)
        }
        OutputDocument::File {
            file,
            encoding,
            flag,
        } => {
            if flags.contains(&flag) {
                return Err(ManifestError::new(
                    Some(&format!("{prefix}.output.flag")),
                    format!("--{flag} is already an argument"),
                ));
            }
            OutputSpec::File {
                field: file,
                encoding,
                flag,
            }
        }
    };

    Ok(CommandSpec {
        backend,
        permission,
        args: validated_args,
        output,
    })
}

/// Accepts `https://` anywhere and plain `http://` for a loopback host only,
/// which is where a server under development or test lives.
fn is_secure_url(url: &str) -> bool {
    if url.starts_with("https://") {
        return true;
    }
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let host = host.rsplit('@').next().unwrap_or(host);
    let host = host
        .strip_prefix('[')
        .map(|rest| rest.split(']').next().unwrap_or(rest))
        .unwrap_or_else(|| host.split(':').next().unwrap_or(host));
    host == "127.0.0.1" || host == "localhost" || host == "::1"
}

/// Turns a field name into its default flag: `pageSize` becomes
/// `page-size`, `file_id` becomes `file-id`.
pub fn kebab_case(field: &str) -> String {
    let mut output = String::with_capacity(field.len() + 2);
    let mut previous_lower = false;
    for character in field.chars() {
        if character == '_' {
            output.push('-');
            previous_lower = false;
            continue;
        }
        if character.is_ascii_uppercase() {
            if previous_lower {
                output.push('-');
            }
            output.push(character.to_ascii_lowercase());
            previous_lower = false;
            continue;
        }
        output.push(character);
        previous_lower = character.is_ascii_lowercase() || character.is_ascii_digit();
    }
    output
}

fn validate_flag(location: &str, flag: &str) -> Result<(), ManifestError> {
    if flag.is_empty() || flag.starts_with('-') {
        return Err(ManifestError::new(
            Some(location),
            "flag must be a bare name without dashes",
        ));
    }
    for character in flag.chars() {
        let allowed =
            character.is_ascii_lowercase() || character.is_ascii_digit() || character == '-';
        if !allowed {
            return Err(ManifestError::new(
                Some(location),
                format!("--{flag} must use lowercase letters, digits, and hyphens"),
            ));
        }
    }
    if flag == "json" || flag == "account" || flag == "help" {
        return Err(ManifestError::new(
            Some(location),
            format!("--{flag} is provided by the runtime"),
        ));
    }
    Ok(())
}

/// Returns the `{name}` placeholders of a URL template in order.
pub(crate) fn placeholders(template: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        let after = &rest[start + 1..];
        let Some(end) = after.find('}') else {
            break;
        };
        names.push(after[..end].to_owned());
        rest = &after[end + 1..];
    }
    names
}
