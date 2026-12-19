//! Clean canonical YAML serialization, atomic manifest writing, and name/tool parsing.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use ansi_plugin::{
    AuthSpec, CallHooks, ListenerSpec, McpSpec, OAuthProvider, Permission, PluginManifest,
    PluginName, StdioCwd, WebhookSpec, WebhookVerify, parse_manifest,
};

use super::super::{CliError, session_backend_error, usage_error};
use ansi_frontend::plugins::store::MANIFEST_FILE;

/// Editable manifest fields written to `plugin.yaml` without needing a precomputed
/// content address.
pub(super) struct ManifestDraft {
    pub(super) name: PluginName,
    pub(super) version: u32,
    pub(super) description: String,
    pub(super) mcp: Option<McpSpec>,
    pub(super) auth: Option<AuthSpec>,
    pub(super) headers: BTreeMap<String, String>,
    pub(super) tools: BTreeMap<String, Permission>,
    pub(super) hooks: Option<CallHooks>,
    pub(super) policy: Option<String>,
    pub(super) webhook: Option<WebhookSpec>,
    pub(super) listener: Option<ListenerSpec>,
}

impl From<&PluginManifest> for ManifestDraft {
    fn from(manifest: &PluginManifest) -> Self {
        Self {
            name: manifest.name.clone(),
            version: manifest.version,
            description: manifest.description.clone(),
            mcp: manifest.mcp.clone(),
            auth: manifest.auth.clone(),
            headers: manifest.headers.clone(),
            tools: manifest.tools.clone(),
            hooks: manifest.hooks.clone(),
            policy: manifest.policy.clone(),
            webhook: manifest.webhook.clone(),
            listener: manifest.listener.clone(),
        }
    }
}

/// Renders a [`ManifestDraft`] as minimal, readable YAML.
pub(super) fn render_manifest_yaml(manifest: &ManifestDraft) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "name: {}", manifest.name);
    let _ = writeln!(out, "version: {}", manifest.version);
    let _ = writeln!(out, "description: {}", yaml_scalar(&manifest.description));

    if let Some(mcp) = &manifest.mcp {
        match mcp {
            McpSpec::Http(url) => {
                let _ = writeln!(out, "mcp: {}", yaml_scalar(url));
            }
            McpSpec::Stdio(stdio) => {
                out.push_str("mcp:\n");
                let cmd_items: Vec<String> = stdio.command.iter().map(|s| yaml_quoted(s)).collect();
                let _ = writeln!(out, "  command: [{}]", cmd_items.join(", "));
                if !stdio.env.is_empty() {
                    let env_items: Vec<String> = stdio.env.iter().map(|s| yaml_scalar(s)).collect();
                    let _ = writeln!(out, "  env: [{}]", env_items.join(", "));
                }
                if stdio.cwd != StdioCwd::Workspace {
                    let _ = writeln!(out, "  cwd: plugin");
                }
            }
        }
    }

    if let Some(auth) = &manifest.auth {
        let is_stdio = manifest.mcp.as_ref().is_some_and(|m| m.stdio().is_some());
        match auth {
            AuthSpec::None => {
                if !is_stdio {
                    out.push_str("auth: none\n");
                }
            }
            AuthSpec::Bearer { env } => match env {
                None => out.push_str("auth: bearer\n"),
                Some(env_name) => {
                    out.push_str("auth:\n");
                    out.push_str("  kind: bearer\n");
                    let _ = writeln!(out, "  env: {}", yaml_scalar(env_name));
                }
            },
            AuthSpec::Header {
                header,
                prefix,
                env,
            } => {
                out.push_str("auth:\n");
                out.push_str("  kind: header\n");
                let _ = writeln!(out, "  header: {}", yaml_scalar(header));
                if let Some(prefix) = prefix {
                    let _ = writeln!(out, "  prefix: {}", yaml_quoted(prefix));
                }
                if let Some(env_name) = env {
                    let _ = writeln!(out, "  env: {}", yaml_scalar(env_name));
                }
            }
            AuthSpec::OAuth2 {
                provider,
                scopes,
                identity,
                client,
            } => {
                let is_default = *provider == OAuthProvider::Mcp
                    && scopes.is_empty()
                    && identity.is_none()
                    && client.is_none();
                if !is_default {
                    out.push_str("auth:\n");
                    if *provider != OAuthProvider::Mcp {
                        let _ = writeln!(out, "  provider: google");
                    }
                    if !scopes.is_empty() {
                        let scopes: Vec<String> = scopes.iter().map(|s| yaml_scalar(s)).collect();
                        let _ = writeln!(out, "  scopes: [{}]", scopes.join(", "));
                    }
                    if let Some(identity) = identity {
                        let _ = writeln!(
                            out,
                            "  identity: {{tool: {}, field: {}}}",
                            yaml_scalar(&identity.tool),
                            yaml_scalar(&identity.field)
                        );
                    }
                    if let Some(client) = client {
                        if let Some(id) = &client.client_id {
                            let _ = writeln!(out, "  client_id: {}", yaml_scalar(id));
                        }
                        if let Some(env) = &client.client_id_env {
                            let _ = writeln!(out, "  client_id_env: {}", yaml_scalar(env));
                        }
                        if let Some(env) = &client.client_secret_env {
                            let _ = writeln!(out, "  client_secret_env: {}", yaml_scalar(env));
                        }
                    }
                }
            }
        }
    }

    if !manifest.headers.is_empty() {
        out.push_str("headers:\n");
        for (name, value) in &manifest.headers {
            let _ = writeln!(out, "  {}: {}", yaml_scalar(name), yaml_scalar(value));
        }
    }

    if !manifest.tools.is_empty() {
        out.push_str("tools:\n");
        for (tool, permission) in &manifest.tools {
            let _ = writeln!(out, "  {}: {}", yaml_scalar(tool), permission.name());
        }
    }

    if let Some(hooks) = &manifest.hooks {
        out.push_str("hooks:\n");
        for (key, values) in [
            ("before-call", hooks.before_call.as_ref()),
            ("after-call", hooks.after_call.as_ref()),
            ("env", Some(&hooks.env)),
        ] {
            if let Some(values) = values.filter(|items| !items.is_empty()) {
                let items: Vec<_> = values.iter().map(|s| yaml_quoted(s)).collect();
                let _ = writeln!(out, "  {key}: [{}]", items.join(", "));
            }
        }
    }

    if let Some(policy) = &manifest.policy {
        let _ = writeln!(out, "policy: {}", yaml_quoted(policy));
    }

    if let Some(webhook) = &manifest.webhook {
        out.push_str("webhook:\n");
        match &webhook.verify {
            WebhookVerify::None => {}
            WebhookVerify::Bearer => out.push_str("  verify: bearer\n"),
            WebhookVerify::HmacSha256 { header, prefix } => match prefix {
                Some(prefix) => {
                    let _ = writeln!(
                        out,
                        "  verify: {{hmac_sha256: {}, prefix: {}}}",
                        yaml_scalar(header),
                        yaml_quoted(prefix)
                    );
                }
                None => {
                    let _ = writeln!(out, "  verify: {{hmac_sha256: {}}}", yaml_scalar(header));
                }
            },
        }
        let _ = writeln!(out, "  event: {}", yaml_quoted(&webhook.event));
        if let Some(idempotency) = &webhook.idempotency {
            let _ = writeln!(out, "  idempotency: {}", yaml_quoted(idempotency));
        }
    }

    if let Some(listener) = &manifest.listener {
        out.push_str("listener:\n");
        let cmd: Vec<String> = listener.command.iter().map(|s| yaml_quoted(s)).collect();
        let _ = writeln!(out, "  command: [{}]", cmd.join(", "));
        if listener.http {
            out.push_str("  http: true\n");
        }
        if !listener.env.is_empty() {
            let env_items: Vec<String> = listener.env.iter().map(|s| yaml_scalar(s)).collect();
            let _ = writeln!(out, "  env: [{}]", env_items.join(", "));
        }
    }

    out
}

/// Validates and atomically writes `plugin.yaml` inside `directory`.
pub(super) fn write_manifest(
    directory: &Path,
    manifest: &ManifestDraft,
) -> Result<PathBuf, CliError> {
    let rendered = render_manifest_yaml(manifest);
    parse_manifest(rendered.as_bytes()).map_err(|error| {
        session_backend_error(format!("generated manifest failed validation: {error}"))
    })?;
    fs::create_dir_all(directory)?;
    let path = directory.join(MANIFEST_FILE);
    let tmp = directory.join(format!(".{MANIFEST_FILE}.tmp"));
    fs::write(&tmp, rendered.as_bytes())?;
    fs::rename(&tmp, &path)?;
    Ok(path)
}

/// Infers a valid plugin slug from an HTTP MCP URL or server name.
pub(super) fn infer_plugin_name(url: &str, server_name: Option<&str>) -> Option<String> {
    if let Some(host) = extract_host(url) {
        let lower = host.to_ascii_lowercase();
        if lower != "localhost" && lower != "127.0.0.1" && lower != "::1" {
            let labels: Vec<&str> = lower.split('.').collect();
            // e.g. mcp.linear.app -> linear; api.sentry.dev -> sentry; gmailmcp.googleapis.com -> gmail
            let candidate = if labels.len() >= 3 && matches!(labels[0], "mcp" | "api" | "www") {
                labels[1]
            } else if labels.len() >= 2 {
                labels[0].strip_suffix("mcp").unwrap_or(labels[0])
            } else {
                labels[0]
            };
            if let Some(slug) = slugify_plugin_name(candidate) {
                return Some(slug);
            }
        }
    }
    if let Some(name) = server_name
        && let Some(slug) = slugify_plugin_name(name)
    {
        return Some(slug);
    }
    None
}

/// Turns free-form text (such as an MCP `serverInfo.name`) into a valid [`PluginName`].
pub(super) fn slugify_plugin_name(raw: &str) -> Option<String> {
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !slug.is_empty() && !prev_dash {
            slug.push('-');
            prev_dash = true;
        }
    }
    let slug = slug.trim_matches('-').to_owned();
    PluginName::new(&slug).ok().map(|n| n.as_str().to_owned())
}

/// Parses `TOOL` or `TOOL:PERMISSION` for `--allow` flags.
pub(super) fn parse_tool_permission(
    spec: &str,
    default_permission: Permission,
) -> Result<(String, Permission), CliError> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err(usage_error("tool specification must not be empty"));
    }
    let (name, perm) = match trimmed.split_once(':') {
        Some((name, perm_str)) => {
            let perm = match perm_str.trim().to_ascii_lowercase().as_str() {
                "read" => Permission::Read,
                "write" => Permission::Write,
                "sensitive" => Permission::Sensitive,
                "destructive" => Permission::Destructive,
                other => {
                    return Err(usage_error(format!(
                        "invalid permission {other:?} for tool {name:?}; expected read, write, sensitive, or destructive"
                    )));
                }
            };
            (name.trim(), perm)
        }
        None => (trimmed, default_permission),
    };
    if name.is_empty() {
        return Err(usage_error("tool name must not be empty"));
    }
    Ok((name.to_owned(), perm))
}

fn extract_host(url: &str) -> Option<&str> {
    let (_, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host_port = authority.rsplit('@').next()?;
    if let Some(bracketed) = host_port.strip_prefix('[') {
        bracketed.split(']').next()
    } else {
        host_port.split(':').next()
    }
}

fn yaml_scalar(value: &str) -> String {
    let needs_quotes = value.is_empty()
        || value.starts_with([
            ' ', '-', '?', ':', ',', '[', ']', '{', '}', '#', '&', '*', '!', '|', '>', '\'', '"',
            '%', '@', '`',
        ])
        || value.ends_with([' ', ':'])
        || value.contains(": ")
        || value.contains(" #")
        || value.contains(['\n', '\r', '\t', '"', '\'', '{', '}', '[', ']'])
        || matches!(
            value.to_ascii_lowercase().as_str(),
            "true" | "false" | "null" | "yes" | "no" | "on" | "off" | "~"
        );
    if needs_quotes {
        yaml_quoted(value)
    } else {
        value.to_owned()
    }
}

fn yaml_quoted(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| format!("\"{value}\""))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ansi_plugin::{IdentitySpec, ListenerSpec, OAuthClientSpec, StdioMcpSpec, WebhookSpec};

    #[test]
    fn infer_and_slugify_plugin_names() {
        assert_eq!(
            infer_plugin_name("https://mcp.linear.app/mcp", None).as_deref(),
            Some("linear")
        );
        assert_eq!(
            infer_plugin_name("https://gmailmcp.googleapis.com/mcp", None).as_deref(),
            Some("gmail")
        );
        assert_eq!(
            infer_plugin_name("https://api.sentry.dev/mcp", None).as_deref(),
            Some("sentry")
        );
        assert_eq!(
            infer_plugin_name("http://127.0.0.1:8080/mcp", Some("Local Notes MCP")).as_deref(),
            Some("local-notes-mcp")
        );
        assert_eq!(slugify_plugin_name("ansi"), None);
    }

    #[test]
    fn parse_tool_permission_accepts_defaults_and_explicit_levels() {
        assert_eq!(
            parse_tool_permission("list_issues", Permission::Read).unwrap(),
            ("list_issues".to_owned(), Permission::Read)
        );
        assert_eq!(
            parse_tool_permission("create_issue:write", Permission::Read).unwrap(),
            ("create_issue".to_owned(), Permission::Write)
        );
        assert_eq!(
            parse_tool_permission("send_mail:sensitive", Permission::Read).unwrap(),
            ("send_mail".to_owned(), Permission::Sensitive)
        );
        assert_eq!(
            parse_tool_permission("drop_table:destructive", Permission::Read).unwrap(),
            ("drop_table".to_owned(), Permission::Destructive)
        );
        assert!(parse_tool_permission("foo:bogus", Permission::Read).is_err());
    }

    #[test]
    fn render_manifest_round_trips_every_transport_and_auth_mode() {
        let mut tools = BTreeMap::new();
        tools.insert("list_items".to_owned(), Permission::Read);
        tools.insert("delete_item".to_owned(), Permission::Destructive);

        let mut headers = BTreeMap::new();
        headers.insert("x-tenant".to_owned(), "acme: prod".to_owned());

        let drafts = vec![
            // Default OAuth2 MCP (auth block omitted)
            ManifestDraft {
                name: PluginName::new("linear").unwrap(),
                version: 1,
                description: "Linear issues.".to_owned(),
                mcp: Some(McpSpec::Http("https://mcp.linear.app/mcp".to_owned())),
                auth: Some(AuthSpec::OAuth2 {
                    provider: OAuthProvider::Mcp,
                    scopes: Vec::new(),
                    identity: None,
                    client: None,
                }),
                headers: BTreeMap::new(),
                tools: tools.clone(),
                hooks: Some(CallHooks {
                    before_call: Some(vec!["check".into(), "argument with spaces".into()]),
                    after_call: Some(vec!["./finish".into()]),
                    env: vec!["TENANT".into()],
                }),
                policy: Some("policies/writes: v2.rbr".to_owned()),
                webhook: None,
                listener: None,
            },
            // OAuth2 with scopes, identity, and pre-registered client
            ManifestDraft {
                name: PluginName::new("corp").unwrap(),
                version: 1,
                description: "Corp MCP: internal".to_owned(),
                mcp: Some(McpSpec::Http("https://mcp.corp.example/mcp".to_owned())),
                auth: Some(AuthSpec::OAuth2 {
                    provider: OAuthProvider::Mcp,
                    scopes: vec!["read".to_owned(), "write".to_owned()],
                    identity: Some(IdentitySpec {
                        tool: "whoami".to_owned(),
                        field: "email".to_owned(),
                    }),
                    client: Some(OAuthClientSpec {
                        client_id: Some("cid-1".to_owned()),
                        client_id_env: None,
                        client_secret_env: Some("CORP_SECRET".to_owned()),
                    }),
                }),
                headers: headers.clone(),
                tools: tools.clone(),
                hooks: None,
                policy: None,
                webhook: None,
                listener: None,
            },
            // Header auth + webhook + listener
            ManifestDraft {
                name: PluginName::new("custom-api").unwrap(),
                version: 1,
                description: "Header API.".to_owned(),
                mcp: Some(McpSpec::Http("https://api.example.test/mcp".to_owned())),
                auth: Some(AuthSpec::Header {
                    header: "x-api-key".to_owned(),
                    prefix: Some("Key ".to_owned()),
                    env: Some("API_KEY".to_owned()),
                }),
                headers,
                tools: tools.clone(),
                hooks: None,
                policy: None,
                webhook: Some(WebhookSpec {
                    verify: WebhookVerify::HmacSha256 {
                        header: "x-hub-signature-256".to_owned(),
                        prefix: Some("sha256=".to_owned()),
                    },
                    event: "github.{header:x-github-event}".to_owned(),
                    idempotency: Some("{header:x-github-delivery}".to_owned()),
                }),
                listener: Some(ListenerSpec {
                    command: vec!["node".to_owned(), "bridge.js".to_owned()],
                    http: false,
                    env: vec!["BRIDGE_TOKEN".to_owned()],
                }),
            },
            // Listener with http proxy (no declarative webhook)
            ManifestDraft {
                name: PluginName::new("proxy-bridge").unwrap(),
                version: 1,
                description: "HTTP listener bridge.".to_owned(),
                mcp: None,
                auth: None,
                headers: BTreeMap::new(),
                tools: BTreeMap::new(),
                hooks: None,
                policy: None,
                webhook: None,
                listener: Some(ListenerSpec {
                    command: vec!["node".to_owned(), "proxy.js".to_owned()],
                    http: true,
                    env: vec!["BRIDGE_TOKEN".to_owned()],
                }),
            },
            // Stdio MCP (auth: none must be omitted)
            ManifestDraft {
                name: PluginName::new("postgres").unwrap(),
                version: 1,
                description: "Local Postgres MCP.".to_owned(),
                mcp: Some(McpSpec::Stdio(StdioMcpSpec {
                    command: vec![
                        "npx".to_owned(),
                        "-y".to_owned(),
                        "@modelcontextprotocol/server-postgres".to_owned(),
                    ],
                    env: vec!["DATABASE_URL".to_owned()],
                    cwd: StdioCwd::Plugin,
                })),
                auth: Some(AuthSpec::None),
                headers: BTreeMap::new(),
                tools,
                hooks: None,
                policy: None,
                webhook: None,
                listener: None,
            },
        ];

        for draft in drafts {
            let rendered = render_manifest_yaml(&draft);
            let parsed = parse_manifest(rendered.as_bytes()).unwrap_or_else(|e| {
                panic!("failed to parse rendered YAML:\n{rendered}\nerror: {e}")
            });
            assert_eq!(parsed.name, draft.name);
            assert_eq!(parsed.description, draft.description);
            assert_eq!(parsed.mcp, draft.mcp);
            assert_eq!(parsed.auth, draft.auth);
            assert_eq!(parsed.headers, draft.headers);
            assert_eq!(parsed.tools, draft.tools);
            assert_eq!(parsed.hooks, draft.hooks);
            assert_eq!(parsed.policy, draft.policy);
            assert_eq!(parsed.webhook, draft.webhook);
            assert_eq!(parsed.listener, draft.listener);
        }
    }
}
