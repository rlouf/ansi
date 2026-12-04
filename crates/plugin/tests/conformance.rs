use ansi_plugin::{
    Decision, ErrorCode, Grants, MANIFEST_VERSION, OAuthProvider, Permission, Source,
    ToolCatalogue, ToolSpec, decide, parse_manifest,
};
use serde_json::json;

#[test]
fn minimal_mcp_manifest_defaults_auth_and_maps_tool_permissions() {
    let source = br#"
name: example
version: 1
description: Search.
mcp: https://example.test/mcp
tools:
  search: read
  create_item: write
"#;
    let manifest = parse_manifest(source).unwrap();
    assert_eq!(manifest.mcp.as_deref(), Some("https://example.test/mcp"));
    let auth = manifest.auth.as_ref().unwrap();
    assert_eq!(auth.provider, OAuthProvider::Mcp);
    assert!(auth.scopes.is_empty());
    assert_eq!(manifest.tools["search"], Permission::Read);
    assert_eq!(manifest.tools["create_item"], Permission::Write);
    assert_eq!(
        decide(
            manifest.tools["search"],
            &Grants::new([Permission::Read]),
            Source::Model
        ),
        Decision::Allowed
    );
    let mut catalogue = ToolCatalogue::default();
    catalogue.insert(
        "search",
        ToolSpec {
            description: String::new(),
            input_schema: json!({
                "type": "object",
                "properties": {"query": {"type": "string"}},
                "required": ["query"],
                "additionalProperties": false
            }),
        },
    );
    assert!(
        catalogue
            .validate("search", &json!({"query": "hi"}))
            .is_ok()
    );
    assert!(catalogue.validate("search", &json!({})).is_err());
}

#[test]
fn bundled_plugins_use_version_1_manifests() {
    for bytes in [
        include_bytes!("../../../plugins/gmail/plugin.yaml").as_slice(),
        include_bytes!("../../../plugins/drive/plugin.yaml"),
        include_bytes!("../../../plugins/linear/plugin.yaml"),
        include_bytes!("../../../plugins/granola/plugin.yaml"),
    ] {
        let manifest = parse_manifest(bytes).unwrap();
        assert_eq!(manifest.version, MANIFEST_VERSION);
        assert_eq!(manifest.version, 1);
        assert!(manifest.mcp.is_some());
        assert!(!manifest.tools.is_empty());
    }
}

const GMAIL: &str = r#"
name: gmail
version: 1
description: Search and read Gmail, download attachments.
help: HELP.md
mcp: https://gmailmcp.googleapis.com/mcp/v1
auth:
  provider: google
  scopes: [https://www.googleapis.com/auth/gmail.readonly]
tools:
  search_threads: read
  send_draft: sensitive
"#;

#[test]
fn manifest_validation_rejects_inconsistent_declarations() {
    fn variant(replace: &str, with: &str) -> String {
        assert!(GMAIL.contains(replace), "fixture lacks {replace}");
        GMAIL.replacen(replace, with, 1)
    }

    let cases: Vec<(String, &str)> = vec![
        (variant("name: gmail", "name: Gmail"), "name"),
        (variant("version: 1", "version: 2"), "must be 1"),
        (
            variant(
                "mcp: https://gmailmcp.googleapis.com/mcp/v1",
                "mcp: http://x",
            ),
            "mcp",
        ),
        (
            variant(
                "scopes: [https://www.googleapis.com/auth/gmail.readonly]",
                "scopes: []",
            ),
            "auth.scopes",
        ),
        (variant("help: HELP.md", "help: ../HELP.md"), "help"),
        (
            variant("  search_threads:", "  help:"),
            "reserved for /tools/<plugin>/help",
        ),
        (
            variant("  search_threads:", "  bad/tool:"),
            "invalid tool name",
        ),
        (
            "name: empty\nversion: 1\ndescription: Empty.\n".to_owned(),
            "must declare at least one tool, webhook, or listener",
        ),
        (
            "name: orphan\nversion: 1\ndescription: Orphan.\nauth: {provider: mcp}\nwebhook: {event: x.y}\n".to_owned(),
            "auth requires mcp",
        ),
        (
            "name: no-tools\nversion: 1\ndescription: No tools.\nmcp: https://example.test/mcp\n".to_owned(),
            "mcp requires at least one tool",
        ),
        (
            "name: legacy\nversion: 1\ndescription: Legacy.\ncommands: {}\n".to_owned(),
            "unknown field `commands`",
        ),
    ];
    for (source, expected) in cases {
        let error = parse_manifest(source.as_bytes()).expect_err(expected);
        let text = error.to_string();
        assert!(text.contains(expected), "{text} should mention {expected}");
    }
}

#[test]
fn loopback_servers_may_use_plain_http() {
    for url in [
        "http://127.0.0.1:8080/mcp",
        "http://localhost/mcp",
        "http://[::1]:9/mcp",
    ] {
        let source = GMAIL.replace(
            "mcp: https://gmailmcp.googleapis.com/mcp/v1",
            &format!("mcp: {url}"),
        );
        assert!(parse_manifest(source.as_bytes()).is_ok(), "{url}");
    }
    for url in [
        "http://example.test/mcp",
        "http://127.0.0.1.evil.test/mcp",
        "ftp://localhost/x",
    ] {
        let source = GMAIL.replace(
            "mcp: https://gmailmcp.googleapis.com/mcp/v1",
            &format!("mcp: {url}"),
        );
        assert!(parse_manifest(source.as_bytes()).is_err(), "{url}");
    }
}

#[test]
fn permissions_follow_the_one_rule() {
    let read = Grants::new([Permission::Read]);
    let write = Grants::new([Permission::Read, Permission::Write]);
    let none = Grants::default();

    assert_eq!(
        decide(Permission::Read, &read, Source::Model),
        Decision::Allowed
    );
    assert_eq!(
        decide(Permission::Read, &none, Source::Model),
        Decision::Denied
    );
    assert_eq!(
        decide(Permission::Write, &read, Source::Model),
        Decision::Denied
    );
    assert_eq!(
        decide(Permission::Write, &write, Source::Model),
        Decision::Allowed
    );
    assert_eq!(
        decide(Permission::Sensitive, &write, Source::Model),
        Decision::ApprovalRequired
    );
    assert_eq!(
        decide(Permission::Destructive, &write, Source::Model),
        Decision::ApprovalRequired
    );
    assert_eq!(
        decide(Permission::Sensitive, &read, Source::Model),
        Decision::Denied
    );
    assert_eq!(
        decide(Permission::Sensitive, &none, Source::Human),
        Decision::Allowed
    );

    let manifest = parse_manifest(GMAIL.as_bytes()).unwrap();
    assert_eq!(manifest.tools["send_draft"], Permission::Sensitive);
}

#[test]
fn error_codes_have_stable_names_and_nonzero_exits() {
    let codes = [
        ErrorCode::InvalidArguments,
        ErrorCode::PermissionDenied,
        ErrorCode::ApprovalRequired,
        ErrorCode::AuthenticationRequired,
        ErrorCode::AuthorizationScopeRequired,
        ErrorCode::AccountAmbiguous,
        ErrorCode::NotFound,
        ErrorCode::RateLimited,
        ErrorCode::InvalidQuery,
        ErrorCode::ConnectorUnavailable,
        ErrorCode::ToolUnavailable,
        ErrorCode::OutputTruncated,
    ];
    let mut exits = Vec::new();
    for code in codes {
        assert_ne!(code.exit_code(), 0);
        assert!(
            !exits.contains(&code.exit_code()),
            "{} reuses an exit",
            code.name()
        );
        exits.push(code.exit_code());
        let wire = serde_json::to_string(&code).unwrap();
        assert_eq!(wire, format!("\"{}\"", code.name()));
    }
}

#[test]
fn manifests_support_declarative_webhooks_and_supervised_listeners() {
    let webhook_only = br#"
name: github
version: 1
description: GitHub webhook ingress.
webhook:
  verify: {hmac_sha256: X-Hub-Signature-256, prefix: "sha256="}
  event: "github.{header:x-github-event}"
  idempotency: "{header:x-github-delivery}"
"#;
    let manifest = parse_manifest(webhook_only).unwrap();
    assert!(manifest.mcp.is_none());
    assert!(manifest.auth.is_none());
    assert!(manifest.tools.is_empty());
    let hook = manifest.webhook.unwrap();
    assert_eq!(
        hook.verify,
        ansi_plugin::WebhookVerify::HmacSha256 {
            header: "x-hub-signature-256".to_owned(),
            prefix: Some("sha256=".to_owned()),
        }
    );
    assert_eq!(hook.event, "github.{header:x-github-event}");
    assert_eq!(
        hook.idempotency.as_deref(),
        Some("{header:x-github-delivery}")
    );

    let listener = br#"
name: slack
version: 1
description: Slack bridge.
listener:
  command: ["uvx", "ansi-plugin-slack", "listen"]
  http: true
  env: ["SLACK_BOT_TOKEN"]
"#;
    let manifest = parse_manifest(listener).unwrap();
    let spec = manifest.listener.unwrap();
    assert_eq!(spec.command, vec!["uvx", "ansi-plugin-slack", "listen"]);
    assert!(spec.http);
    assert_eq!(spec.env, vec!["SLACK_BOT_TOKEN"]);

    // Reject webhook + listener.http conflict.
    let conflict = br#"
name: bad
version: 1
description: Conflict.
webhook: {event: bad.hook}
listener: {command: ["echo"], http: true}
"#;
    assert!(parse_manifest(conflict).is_err());
}
