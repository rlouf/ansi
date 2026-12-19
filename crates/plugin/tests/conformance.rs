use ansi_plugin::{
    AuthSpec, Decision, ErrorCode, Grants, MANIFEST_VERSION, OAuthClientSpec, OAuthProvider,
    Permission, Source, StdioCwd, ToolCatalogue, ToolSpec, decide, parse_manifest,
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
    assert_eq!(manifest.version, MANIFEST_VERSION);
    assert_eq!(manifest.mcp_url(), Some("https://example.test/mcp"));
    assert_eq!(
        manifest.auth.as_ref(),
        Some(&AuthSpec::OAuth2 {
            provider: OAuthProvider::Mcp,
            scopes: Vec::new(),
            identity: None,
            client: None,
        })
    );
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
    assert!(catalogue.get("search").is_some());
    assert_eq!(catalogue.names(), vec!["search"]);
}

const GMAIL: &str = r#"
name: gmail
version: 1
description: Search and read Gmail, download attachments.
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

    // Reject invalid listener.env variable names.
    let bad_env = br#"
name: bad-env
version: 1
description: Bad listener env.
listener: {command: ["echo"], env: ["BAD=NAME"]}
"#;
    assert!(parse_manifest(bad_env).is_err());
}

#[test]
fn manifests_support_http_auth_modes_headers_and_stdio_mcp() {
    let no_auth = parse_manifest(
        br#"
name: local
version: 1
description: Local unauthenticated MCP.
mcp: http://127.0.0.1:8080/mcp
auth: none
headers:
  X-Tenant: acme
tools:
  ping: read
"#,
    )
    .unwrap();
    assert_eq!(no_auth.auth.as_ref(), Some(&AuthSpec::None));
    assert_eq!(
        no_auth.headers.get("x-tenant").map(String::as_str),
        Some("acme")
    );

    let bearer = parse_manifest(
        br#"
name: internal
version: 1
description: Static bearer MCP.
mcp: https://api.example.test/mcp
auth:
  kind: bearer
  env: INTERNAL_TOKEN
tools:
  search: read
"#,
    )
    .unwrap();
    assert_eq!(
        bearer.auth.as_ref(),
        Some(&AuthSpec::Bearer {
            env: Some("INTERNAL_TOKEN".to_owned()),
        })
    );

    let bearer_short = parse_manifest(
        br#"
name: short-bearer
version: 1
description: Bearer shorthand.
mcp: https://api.example.test/mcp
auth: bearer
tools:
  search: read
"#,
    )
    .unwrap();
    assert_eq!(
        bearer_short.auth.as_ref(),
        Some(&AuthSpec::Bearer { env: None })
    );

    let header_auth = parse_manifest(
        br#"
name: keyed
version: 1
description: API key header MCP.
mcp: https://api.example.test/mcp
auth:
  kind: header
  header: X-API-Key
  prefix: "Key "
  env: KEYED_API_KEY
tools:
  lookup: read
"#,
    )
    .unwrap();
    assert_eq!(
        header_auth.auth.as_ref(),
        Some(&AuthSpec::Header {
            header: "x-api-key".to_owned(),
            prefix: Some("Key ".to_owned()),
            env: Some("KEYED_API_KEY".to_owned()),
        })
    );

    let static_oauth = parse_manifest(
        br#"
name: corporate
version: 1
description: Pre-registered OAuth client.
mcp: https://corp.example.test/mcp
auth:
  provider: mcp
  client_id: corp-app-123
  client_secret_env: CORP_CLIENT_SECRET
  scopes: [read]
tools:
  query: read
"#,
    )
    .unwrap();
    assert_eq!(
        static_oauth.auth.as_ref(),
        Some(&AuthSpec::OAuth2 {
            provider: OAuthProvider::Mcp,
            scopes: vec!["read".to_owned()],
            identity: None,
            client: Some(OAuthClientSpec {
                client_id: Some("corp-app-123".to_owned()),
                client_id_env: None,
                client_secret_env: Some("CORP_CLIENT_SECRET".to_owned()),
            }),
        })
    );

    let stdio = parse_manifest(
        br#"
name: postgres
version: 1
description: Local Postgres MCP over stdio.
mcp:
  command: ["npx", "-y", "@modelcontextprotocol/server-postgres"]
  env: [DATABASE_URL]
  cwd: plugin
tools:
  query: read
"#,
    )
    .unwrap();
    let spec = stdio.stdio_mcp().unwrap();
    assert_eq!(
        spec.command,
        vec!["npx", "-y", "@modelcontextprotocol/server-postgres"]
    );
    assert_eq!(spec.env, vec!["DATABASE_URL"]);
    assert_eq!(spec.cwd, StdioCwd::Plugin);
    assert_eq!(stdio.auth.as_ref(), Some(&AuthSpec::None));

    // Invalid combinations are rejected.
    for (bad, expected) in [
        (
            "name: a\nversion: 1\ndescription: x\nmcp: {command: [echo]}\nauth: bearer\ntools: {ping: read}\n",
            "stdio mcp does not support HTTP auth",
        ),
        (
            "name: a\nversion: 1\ndescription: x\nmcp: {command: [echo]}\nheaders: {X-A: b}\ntools: {ping: read}\n",
            "headers require an HTTP mcp endpoint",
        ),
        (
            "name: a\nversion: 1\ndescription: x\nmcp: https://x.test/mcp\nauth: {kind: header}\ntools: {ping: read}\n",
            "header auth requires a header name",
        ),
        (
            "name: a\nversion: 1\ndescription: x\nmcp: https://x.test/mcp\nauth: bearer\nheaders: {Authorization: Bearer secret}\ntools: {ping: read}\n",
            "conflicts with oauth2/bearer auth",
        ),
        (
            "name: a\nversion: 1\ndescription: x\nmcp: https://x.test/mcp\nauth: {kind: header, header: X-Key}\nheaders: {x-key: secret}\ntools: {ping: read}\n",
            "conflicts with auth.header",
        ),
        (
            "name: a\nversion: 1\ndescription: x\nmcp: https://x.test/mcp\nauth: {client_id: a, client_id_env: B}\ntools: {ping: read}\n",
            "set only one of client_id or client_id_env",
        ),
    ] {
        let error = parse_manifest(bad.as_bytes()).expect_err(expected);
        assert!(
            error.to_string().contains(expected),
            "{error} should mention {expected}"
        );
    }
}

#[test]
fn a_policy_is_a_path_inside_the_plugin_directory_of_an_mcp_plugin() {
    let base = "name: example\nversion: 1\ndescription: Check.\n";
    let mcp = format!("{base}mcp: https://example.test/mcp\ntools: {{find: read}}\n");
    assert_eq!(parse_manifest(mcp.as_bytes()).unwrap().policy, None);
    for good in ["policy.rbr", "./policies/writes.rbr"] {
        let manifest = parse_manifest(format!("{mcp}policy: {good}\n").as_bytes()).unwrap();
        assert_eq!(manifest.policy.as_deref(), Some(good));
    }
    for bad in [
        "''",
        "'  '",
        "/etc/policy.rbr",
        "../policy.rbr",
        "policies/../../policy.rbr",
        "[policy.rbr, other.rbr]",
        // Inside the directory, and no file.
        ".",
        "./",
        "policies/",
        "policies/.",
    ] {
        assert!(
            parse_manifest(format!("{mcp}policy: {bad}\n").as_bytes()).is_err(),
            "{bad}"
        );
    }
    assert!(
        parse_manifest(
            format!("{base}listener: {{command: [listen]}}\npolicy: policy.rbr\n").as_bytes()
        )
        .is_err()
    );
}

#[test]
fn call_hooks_accept_argv_and_executable_names_only_on_mcp_plugins() {
    let base = "name: example\nversion: 1\ndescription: Check.\n";
    let mcp = format!("{base}mcp: https://example.test/mcp\ntools: {{find: read}}\n");
    let with_hooks = format!(
        "{mcp}hooks:\n  before-call: ./authorize\n  after-call: [check, 'a b']\n  env: [TEAM]\n"
    );
    let hooks = parse_manifest(with_hooks.as_bytes())
        .unwrap()
        .hooks
        .unwrap();
    assert_eq!(hooks.before_call.unwrap(), ["./authorize"]);
    assert_eq!(hooks.after_call.unwrap(), ["check", "a b"]);
    assert_eq!(hooks.env, ["TEAM"]);
    for bad in [
        "{}",
        "{before-call: []}",
        "{after-call: ['  ']}",
        "{before-call: test, env: ['X=oops']}",
        "{before: test}",
    ] {
        assert!(
            parse_manifest(format!("{mcp}hooks: {bad}\n").as_bytes()).is_err(),
            "{bad}"
        );
    }
    assert!(
        parse_manifest(
            format!("{base}listener: {{command: [listen]}}\nhooks: {{before-call: check}}\n")
                .as_bytes()
        )
        .is_err()
    );
}
