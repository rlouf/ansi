use ansi_plugin::{
    Decision, ErrorCode, Grants, Permission, Source, ToolCatalogue, ToolSpec, decide,
    parse_manifest,
};
use serde_json::json;

#[test]
fn tool_policy_is_independent_of_cli_and_enforced_as_json_schema() {
    let source = br#"
name: example
version: 3
description: Search.
server: {transport: http, url: https://example.test/mcp}
auth: {provider: mcp, scopes: [read]}
tools:
  search:
    permission: read
    input_schema:
      type: object
      properties:
        mode: {const: safe}
        limit: {type: integer, maximum: 20}
      required: [mode]
      additionalProperties: false
"#;
    let manifest = parse_manifest(source).unwrap();
    let policy = &manifest.tools["search"][0];
    assert_eq!(
        decide(
            policy.permission,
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
            input_schema: policy.input_schema.clone(),
        },
    );
    assert!(
        catalogue
            .validate("search", &json!({"mode":"safe","limit":10}))
            .is_ok()
    );
    for input in [
        json!({"mode":"unsafe"}),
        json!({"mode":"safe","limit":21}),
        json!({"mode":"safe","extra":true}),
    ] {
        assert!(catalogue.validate("search", &input).is_err());
    }
}

#[test]
fn legacy_manifest_migrates_fixed_fields_limits_and_permissions() {
    let manifest = parse_manifest(
        br#"
name: example
version: 2
description: Search.
server: {transport: http, url: https://example.test/mcp}
auth: {provider: mcp, scopes: [read]}
commands:
  search:
    tool: search
    permission: read
    fixed: {mode: safe}
    args: [{field: query, positional: true}, {field: limit, kind: int, max: 20}]
    output: text
"#,
    )
    .unwrap();
    let policy = &manifest.tools["search"][0];
    assert_eq!(policy.input_schema["properties"]["mode"]["const"], "safe");
    assert_eq!(policy.input_schema["properties"]["limit"]["maximum"], 20);
    assert_eq!(policy.permission, Permission::Read);
}

#[test]
fn bundled_plugins_use_tool_policies() {
    for bytes in [
        include_bytes!("../../../plugins/gmail/plugin.yaml").as_slice(),
        include_bytes!("../../../plugins/drive/plugin.yaml"),
        include_bytes!("../../../plugins/linear/plugin.yaml"),
        include_bytes!("../../../plugins/granola/plugin.yaml"),
    ] {
        let manifest = parse_manifest(bytes).unwrap();
        assert_eq!(manifest.version, 3);
        assert!(!manifest.tools.is_empty());
        for policies in manifest.tools.values() {
            assert!(!policies.is_empty());
        }
    }
}

const GMAIL: &str = r#"
name: gmail
version: 2
description: Search and read Gmail, download attachments.
skill: SKILL.md

server:
  transport: http
  url: https://gmailmcp.googleapis.com/mcp/v1

auth:
  provider: google
  scopes: [https://www.googleapis.com/auth/gmail.readonly]

commands:
  search:
    tool: search_threads
    permission: read
    args:
      - {field: query, positional: true}
      - {field: pageSize, flag: limit, default: 20, max: 50, kind: int}
      - {field: pageToken, flag: cursor}
    fixed: {view: THREAD_VIEW_MINIMAL}
    output:
      table: [id, date, from, subject, messages, labelIds]
      rows: threads
      cursor: nextPageToken

  thread.get:
    tool: get_thread
    permission: read
    args:
      - {field: threadId, positional: true}
    fixed: {messageFormat: FULL_CONTENT}
    output:
      thread: {messages: messages, id: id, date: date, from: sender, to: toRecipients, subject: subject, body: plaintextBody, attachments: attachments}

  message.get:
    tool: get_message
    permission: read
    args:
      - {field: messageId, positional: true}
    fixed: {messageFormat: FULL_CONTENT}
    output:
      thread: {messages: ".", id: id, date: date, from: sender, to: toRecipients, subject: subject, body: plaintextBody, attachments: attachments}

  attachment.download:
    http:
      method: GET
      url: "https://gmail.googleapis.com/gmail/v1/users/me/messages/{messageId}/attachments/{id}"
    permission: read
    args:
      - {field: messageId, positional: true}
      - {field: id, positional: true}
    output: {file: data, encoding: base64url, flag: output}

  read:
    tool: read_file_content
    permission: read
    args:
      - {field: fileId, positional: true}
    output: {text: fileContent}

  draft.send:
    tool: send_draft
    permission: sensitive
    args:
      - {field: draftId, positional: true}
    output: {fields: [id, threadId]}
"#;

#[test]
fn manifest_validation_rejects_inconsistent_declarations() {
    fn variant(replace: &str, with: &str) -> String {
        assert!(GMAIL.contains(replace), "fixture lacks {replace}");
        GMAIL.replacen(replace, with, 1)
    }

    let cases: Vec<(String, &str)> = vec![
        (variant("name: gmail", "name: Gmail"), "name"),
        (variant("version: 2", "version: 1"), "must be 2"),
        (
            variant(
                "url: https://gmailmcp.googleapis.com/mcp/v1",
                "url: http://x",
            ),
            "server.url",
        ),
        (
            variant(
                "scopes: [https://www.googleapis.com/auth/gmail.readonly]",
                "scopes: []",
            ),
            "auth.scopes",
        ),
        (
            variant(
                "      - {field: pageToken, flag: cursor}",
                "      - {field: query, flag: cursor}",
            ),
            "declared twice",
        ),
        (
            variant(
                "      - {field: pageToken, flag: cursor}",
                "      - {field: pageToken, flag: json}",
            ),
            "provided by the runtime",
        ),
        (
            variant(
                "      - {field: pageToken, flag: cursor}",
                "      - {field: pageToken, flag: limit}",
            ),
            "--limit is declared twice",
        ),
        (
            variant(
                "      - {field: query, positional: true}",
                "      - {field: query, positional: true, flag: q}",
            ),
            "no flag",
        ),
        (
            variant(
                "      - {field: threadId, positional: true}",
                "      - {field: threadId, positional: true, kind: bool}",
            ),
            "booleans",
        ),
        (
            variant(
                "    fixed: {view: THREAD_VIEW_MINIMAL}",
                "    fixed: {pageSize: 1}",
            ),
            "collides",
        ),
        (
            variant("attachments/{id}", "attachments/{nope}"),
            "not an argument",
        ),
        (
            variant(
                "    tool: send_draft\n",
                "    tool: send_draft\n    http: {method: GET, url: https://x/y}\n",
            ),
            "both tool and http",
        ),
        (
            variant("output: {fields: [id, threadId]}", "output: pretty"),
            "unknown renderer",
        ),
        (variant("skill: SKILL.md", "skill: ../SKILL.md"), "skill"),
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
            "url: https://gmailmcp.googleapis.com/mcp/v1",
            &format!("url: {url}"),
        );
        assert!(parse_manifest(source.as_bytes()).is_ok(), "{url}");
    }
    for url in [
        "http://example.test/mcp",
        "http://127.0.0.1.evil.test/mcp",
        "ftp://localhost/x",
    ] {
        let source = GMAIL.replace(
            "url: https://gmailmcp.googleapis.com/mcp/v1",
            &format!("url: {url}"),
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
    assert_eq!(
        manifest.tools["send_draft"][0].permission,
        Permission::Sensitive
    );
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
